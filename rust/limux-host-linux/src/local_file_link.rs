use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;

use crate::pane;

const HEADER_READ_LIMIT: usize = 4096;
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
const EXECUTABLE_MODE_BITS: u32 = 0o6111;

// Extensions missing from shared-mime-info 2.4, added only in newer releases,
// or overriding otherwise-allowed source MIME types (`*.exs`, `*.sc`).
const BLOCKED_EXTENSIONS: &[&str] = &[
    "directory",
    "flatpakref",
    "flatpakrepo",
    "appimage",
    "snap",
    "ash",
    "bash",
    "bsh",
    "zsh",
    "fish",
    "tcsh",
    "ksh",
    "ksh93",
    "mksh",
    "dash",
    "nu",
    "expect",
    "exp",
    "pyw",
    "pyi",
    "pl6",
    "p6",
    "raku",
    "phtml",
    "mjs",
    "cjs",
    "jsx",
    "ts",
    "mts",
    "cts",
    "tsx",
    "exs",
    "sc",
    "sed",
    "ps1",
    "psm1",
    "psd1",
    "cmd",
    "vbe",
    "wsf",
    "wsh",
    "jse",
    "run",
    "bin",
    "out",
    "elf",
    "com",
    "command",
];

// Canonical shared-mime-info names matched via `gio::content_type_equals` so
// platform aliases resolve automatically. `text/plain` inheritance is not used
// as an allowlist because desktop entries, scripts, HTML, and SVG inherit it.
const SAFE_TEXT_MIMES: &[&str] = &[
    "text/plain",
    "text/markdown",
    "text/x-readme",
    "text/x-log",
    "text/x-changelog",
    "text/x-copying",
    "text/x-credits",
    "text/x-authors",
    "text/x-install",
    "text/csv",
    "text/tab-separated-values",
    "text/x-patch",
    "text/x-tex",
    "text/x-bibtex",
    "text/troff",
    "text/x-rst",
    "text/org",
    "application/json",
    "application/schema+json",
    "application/toml",
    "application/yaml",
    "text/css",
    "text/x-scss",
    "text/x-sass",
    "application/sql",
    "text/rust",
    "text/x-csrc",
    "text/x-chdr",
    "text/x-c++src",
    "text/x-c++hdr",
    "text/x-go",
    "text/x-java",
    "text/x-kotlin",
    "text/x-csharp",
    "text/x-scala",
    "text/x-haskell",
    "text/x-ocaml",
    "text/x-erlang",
    "text/x-elixir",
    "application/vnd.dart",
    "text/x-makefile",
    "text/x-cmake",
    "text/x-meson",
];

// Checked via `gio::content_type_is_a`, so subtypes (e.g. SVG/XHTML/JNLP under
// `application/xml`) are rejected automatically.
const DANGEROUS_TEXT_MIMES: &[&str] = &[
    "application/x-desktop",
    "application/x-php",
    "application/xml",
    "application/vnd.flatpak.ref",
    "application/vnd.flatpak.repo",
    "application/x-powershell",
    "application/x-mswinurl",
    "application/postscript",
    "application/x-nautilus-link",
    "text/vbscript",
    "text/x-dbus-service",
    "text/x-systemd-unit",
    "text/x-ms-regedit",
];

const SAFE_MEDIA_AND_PDF_MIMES: &[&str] = &[
    "image/png",
    "image/apng",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/bmp",
    "image/tiff",
    "image/avif",
    "image/heif",
    "image/jxl",
    "image/vnd.microsoft.icon",
    "image/x-portable-pixmap",
    "image/x-portable-graymap",
    "image/x-portable-bitmap",
    "image/x-portable-anymap",
    "audio/mpeg",
    "audio/ogg",
    "audio/flac",
    "audio/vnd.wave",
    "audio/mp4",
    "audio/aac",
    "audio/webm",
    "audio/x-vorbis+ogg",
    "audio/x-opus+ogg",
    "audio/x-flac+ogg",
    "audio/x-speex+ogg",
    "audio/x-aiff",
    "video/mp4",
    "video/webm",
    "video/ogg",
    "video/x-matroska",
    "video/quicktime",
    "video/mpeg",
    "video/vnd.avi",
    "video/x-flv",
    "video/3gpp",
    "video/x-theora+ogg",
    "application/pdf",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalFileKind {
    Directory,
    SafeFile,
    UnsafeFile,
    Special,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalFileTarget {
    path: PathBuf,
    kind: LocalFileKind,
}

impl LocalFileTarget {
    pub fn kind(&self) -> LocalFileKind {
        self.kind
    }
}

pub fn is_file_url(url: &str) -> bool {
    url.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
}

fn parse_local_file_url(url: &str, local_hostname: &str) -> Option<PathBuf> {
    if !is_file_url(url) {
        return None;
    }

    let rest = &url[7..];
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    let raw_path = &rest[slash..];

    if host.bytes().any(|b| {
        matches!(b, b'@' | b':' | b'?' | b'#') || b.is_ascii_whitespace() || b.is_ascii_control()
    }) {
        return None;
    }

    let host_is_local = host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || (!local_hostname.is_empty() && host.eq_ignore_ascii_case(local_hostname));
    if !host_is_local {
        return None;
    }

    let decoded = decode_file_url_path(raw_path)?;
    Some(PathBuf::from(OsString::from_vec(decoded)))
}

fn decode_file_url_path(raw_path: &str) -> Option<Vec<u8>> {
    let bytes = raw_path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if matches!(byte, b'?' | b'#') || byte.is_ascii_control() {
            return None;
        }
        if byte == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let decoded = (from_hex_digit(bytes[i + 1])? << 4) | from_hex_digit(bytes[i + 2])?;
            if decoded == 0 || decoded == b'/' {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(byte);
            i += 1;
        }
    }
    Some(out)
}

fn from_hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn classify_local_file_url(url: &str, is_ssh: bool) -> Option<LocalFileTarget> {
    classify_local_file_url_with_host(url, is_ssh, &glib::host_name())
}

fn classify_local_file_url_with_host(
    url: &str,
    is_ssh: bool,
    local_hostname: &str,
) -> Option<LocalFileTarget> {
    if is_ssh {
        return None;
    }
    let path = parse_local_file_url(url, local_hostname)?;
    classify_local_path(&path)
}

fn classify_local_path(original_path: &Path) -> Option<LocalFileTarget> {
    let canonical = fs::canonicalize(original_path).ok()?;
    let meta = fs::symlink_metadata(&canonical).ok()?;

    // Check directory and special types before calling open() so we never
    // trigger side effects on FIFOs, sockets, or device nodes.
    if meta.is_dir() {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::Directory,
        });
    }
    if !meta.is_file() {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::Special,
        });
    }

    if (meta.permissions().mode() & EXECUTABLE_MODE_BITS) != 0
        || has_blocked_extension(original_path)
        || has_blocked_extension(&canonical)
        || filename_looks_unsafe(&canonical)
        || (original_path != canonical && filename_looks_unsafe(original_path))
    {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::UnsafeFile,
        });
    }

    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&canonical)
    else {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::UnsafeFile,
        });
    };

    let fd_meta = file.metadata().ok()?;
    if !fd_meta.is_file() {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::Special,
        });
    }
    if (fd_meta.permissions().mode() & EXECUTABLE_MODE_BITS) != 0 {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::UnsafeFile,
        });
    }

    let mut header = Vec::new();
    if file
        .take(HEADER_READ_LIMIT as u64)
        .read_to_end(&mut header)
        .is_err()
    {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::UnsafeFile,
        });
    }

    let kind = if is_safe_regular_file(&canonical, &header) {
        LocalFileKind::SafeFile
    } else {
        LocalFileKind::UnsafeFile
    };
    Some(LocalFileTarget {
        path: canonical,
        kind,
    })
}

fn filename_looks_unsafe(path: &Path) -> bool {
    let (mime, _) = gio::content_type_guess(Some(path), None);
    !gio::content_type_equals(&mime, "application/octet-stream")
        && !matches_any_mime(&mime, SAFE_TEXT_MIMES)
        && !matches_any_mime(&mime, SAFE_MEDIA_AND_PDF_MIMES)
}

fn is_safe_regular_file(canonical_path: &Path, header: &[u8]) -> bool {
    if has_shebang(header) || looks_like_desktop_entry(header) {
        return false;
    }

    let (combined, _) = gio::content_type_guess(Some(canonical_path), Some(header));
    let content_only =
        (!header.is_empty()).then(|| gio::content_type_guess(None::<&Path>, Some(header)).0);

    if matches_any_mime(&combined, SAFE_TEXT_MIMES) {
        if header.contains(&0) {
            return false;
        }
        let Some(sniffed) = content_only.as_deref() else {
            return true;
        };
        // Newer shared-mime-info chains application/json -> json5 -> javascript
        // -> application/x-executable, so exempt exact JSON types.
        let is_exec = gio::content_type_is_a(sniffed, "application/x-executable")
            && !gio::content_type_equals(sniffed, "application/json")
            && !gio::content_type_equals(sniffed, "application/schema+json");
        let is_dangerous = DANGEROUS_TEXT_MIMES
            .iter()
            .any(|&danger| gio::content_type_is_a(sniffed, danger));
        let is_blocked_html = gio::content_type_is_a(sniffed, "text/html")
            && !(gio::content_type_equals(&combined, "text/markdown")
                && gio::content_type_equals(sniffed, "text/html")
                && strip_utf8_bom(header)
                    .trim_ascii_start()
                    .starts_with(b"<!--"));
        return gio::content_type_is_a(sniffed, "text/plain")
            && !is_exec
            && !is_dangerous
            && !is_blocked_html;
    }

    if matches_any_mime(&combined, SAFE_MEDIA_AND_PDF_MIMES) {
        return content_only.as_deref().is_none_or(|sniffed| {
            matches_any_mime(sniffed, SAFE_MEDIA_AND_PDF_MIMES)
                || is_safe_container_parent(sniffed, &combined)
        });
    }

    false
}

fn matches_any_mime(mime: &str, allowed: &[&str]) -> bool {
    allowed
        .iter()
        .any(|&candidate| gio::content_type_equals(mime, candidate))
}

fn is_safe_container_parent(sniffed: &str, combined: &str) -> bool {
    (gio::content_type_equals(sniffed, "application/x-matroska")
        || gio::content_type_equals(sniffed, "application/ogg"))
        && gio::content_type_is_a(combined, sniffed)
}

fn has_blocked_extension(path: &Path) -> bool {
    // Operate on raw Unix bytes so non-UTF-8 filenames cannot bypass checks,
    // and use rposition so dot-only names like `.directory` or `.bash` match.
    let Some(name) = path.file_name().map(OsStrExt::as_bytes) else {
        return false;
    };
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let ext = &name[dot + 1..];
    BLOCKED_EXTENSIONS
        .iter()
        .any(|blocked| ext.eq_ignore_ascii_case(blocked.as_bytes()))
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes)
}

fn has_shebang(header: &[u8]) -> bool {
    let body = strip_utf8_bom(header);
    // Rust inner attributes (`#![allow(...)]`) are not interpreter shebangs.
    body.starts_with(b"#!") && !body.starts_with(b"#![")
}

fn looks_like_desktop_entry(header: &[u8]) -> bool {
    strip_utf8_bom(header)
        .split(|&byte| byte == b'\n')
        .any(|line| line.trim_ascii() == b"[Desktop Entry]")
}

pub fn open_local_file(parent_widget: &gtk::Widget, target: &LocalFileTarget) {
    dispatch_local_file(parent_widget, target, false);
}

pub fn show_local_file_in_folder(parent_widget: &gtk::Widget, target: &LocalFileTarget) {
    dispatch_local_file(parent_widget, target, true);
}

fn dispatch_local_file(
    parent_widget: &gtk::Widget,
    target: &LocalFileTarget,
    force_show_in_folder: bool,
) {
    let parent_window = parent_widget.root().and_downcast::<gtk::Window>();
    match (target.kind, force_show_in_folder) {
        (LocalFileKind::Directory, _) | (LocalFileKind::SafeFile, false) => {
            launch_path(parent_window.as_ref(), &target.path);
        }
        // Portal open_containing_folder calls blocking open(O_RDONLY) on the
        // target path, which would deadlock on FIFOs or touch device nodes.
        (LocalFileKind::Special, _) => {
            if let Some(parent) = target.path.parent() {
                launch_path(parent_window.as_ref(), parent);
            }
        }
        (LocalFileKind::SafeFile, true) | (LocalFileKind::UnsafeFile, _) => {
            reveal_in_folder(parent_window.as_ref(), &target.path);
        }
    }
}

fn launch_path(parent_window: Option<&gtk::Window>, path: &Path) {
    let file = gio::File::for_path(path);
    let fallback_uri = file.uri().to_string();
    gtk::FileLauncher::new(Some(&file)).launch(
        parent_window,
        gio::Cancellable::NONE,
        move |result| {
            if let Err(err) = result {
                if !is_dialog_cancel(&err) {
                    eprintln!(
                        "limux: FileLauncher::launch failed, falling back to xdg-open: {err}"
                    );
                    pane::spawn_xdg_open(&fallback_uri);
                }
            }
        },
    );
}

fn reveal_in_folder(parent_window: Option<&gtk::Window>, path: &Path) {
    let file = gio::File::for_path(path);
    let fallback_parent = path.parent().map(Path::to_path_buf);
    let fallback_window = parent_window.map(ObjectExt::downgrade);
    gtk::FileLauncher::new(Some(&file)).open_containing_folder(
        parent_window,
        gio::Cancellable::NONE,
        move |result| {
            if let Err(err) = result {
                if !is_dialog_cancel(&err) {
                    eprintln!(
                        "limux: FileLauncher::open_containing_folder failed, falling back to parent folder: {err}"
                    );
                    if let Some(parent) = fallback_parent {
                        let window = fallback_window.and_then(|weak| weak.upgrade());
                        launch_path(window.as_ref(), &parent);
                    }
                }
            }
        },
    );
}

fn is_dialog_cancel(err: &glib::Error) -> bool {
    matches!(
        err.kind::<gtk::DialogError>(),
        Some(gtk::DialogError::Cancelled | gtk::DialogError::Dismissed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CString, OsStr};
    use std::fs::Permissions;
    use std::os::unix::fs::symlink;

    const SAMPLE_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89,
    ];

    const SAMPLE_MKV: &[u8] = b"\x1A\x45\xDF\xA3\x93\x42\x82\x88matroska\x42\x87\x81\x04";
    const SAMPLE_OGG: &[u8] = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
    const SAMPLE_WAV: &[u8] =
        b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x44\xAC\x00\x00\x88\x58\x01\x00\x02\x00\x10\x00data\x00\x00\x00\x00";

    fn file_url_for(path: &Path) -> String {
        let mut out = String::from("file://");
        for &byte in path.as_os_str().as_bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                    out.push(byte as char);
                }
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
        out
    }

    fn write_file(path: &Path, contents: &[u8], mode: u32) {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn parses_valid_local_file_urls_and_decodes_bytes() {
        assert_eq!(
            parse_local_file_url("file:///tmp/hello%20world.txt", "workstation"),
            Some(PathBuf::from("/tmp/hello world.txt"))
        );
        assert_eq!(
            parse_local_file_url("FILE://LOCALHOST/tmp/caf%C3%A9.txt", "workstation"),
            Some(PathBuf::from("/tmp/café.txt"))
        );
        assert_eq!(
            parse_local_file_url("file://WorkStation/etc/hosts", "workstation"),
            Some(PathBuf::from("/etc/hosts"))
        );
        assert_eq!(
            parse_local_file_url("file:///tmp/bad%FFname.txt", "workstation"),
            Some(PathBuf::from(OsString::from_vec(
                b"/tmp/bad\xFFname.txt".to_vec()
            )))
        );
    }

    #[test]
    fn rejects_foreign_hosts_malformed_file_urls_and_non_file_schemes() {
        for url in [
            "https://example.com/file.txt",
            "mailto:user@example.com",
            "é",
            "file://",
            "file://localhost",
            "file://other-host/tmp/file.txt",
            "file://user@localhost/tmp/file.txt",
            "file://localhost:80/tmp/file.txt",
            "file:///tmp/bad%",
            "file:///tmp/bad%2",
            "file:///tmp/bad%ZZ",
            "file:///tmp/nul%00byte",
            "file:///tmp/a%2Fb.txt",
            "file:///tmp/a%2fb.txt",
            "file:///tmp/file.txt?foo=bar",
            "file:///tmp/file.txt#section",
            "file:///tmp/line\nbreak",
        ] {
            assert_eq!(
                parse_local_file_url(url, "workstation"),
                None,
                "should reject {url:?}"
            );
        }
    }

    #[test]
    fn refuses_ssh_tabs_missing_paths_and_broken_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("notes.txt");
        write_file(&txt, b"hello\n", 0o644);
        let broken = dir.path().join("broken.txt");
        symlink(dir.path().join("missing.txt"), &broken).unwrap();

        assert_eq!(
            classify_local_file_url_with_host(&file_url_for(&txt), true, "workstation"),
            None
        );
        assert_eq!(
            classify_local_file_url_with_host(
                &file_url_for(&dir.path().join("nope.txt")),
                false,
                "workstation"
            ),
            None
        );
        assert_eq!(
            classify_local_file_url_with_host(&file_url_for(&broken), false, "workstation"),
            None
        );
    }

    #[test]
    fn classifies_directories_including_root_and_dir_symlinks() {
        assert_eq!(
            classify_local_file_url_with_host("file:///", false, "workstation"),
            Some(LocalFileTarget {
                path: PathBuf::from("/"),
                kind: LocalFileKind::Directory,
            })
        );

        let dir = tempfile::tempdir().unwrap();
        let subdir = dir.path().join("folder");
        fs::create_dir(&subdir).unwrap();
        fs::set_permissions(&subdir, Permissions::from_mode(0o755)).unwrap();
        let canonical = fs::canonicalize(&subdir).unwrap();
        let link = dir.path().join("folder-link");
        symlink(&subdir, &link).unwrap();

        for target in [&subdir, &link] {
            assert_eq!(
                classify_local_file_url_with_host(&file_url_for(target), false, "workstation"),
                Some(LocalFileTarget {
                    path: canonical.clone(),
                    kind: LocalFileKind::Directory,
                })
            );
        }
    }

    #[test]
    fn classifies_safe_text_media_and_pdf_files() {
        let dir = tempfile::tempdir().unwrap();
        let large_text = vec![b'a'; 8192];
        let files: &[(&str, &[u8])] = &[
            ("notes.txt", b"hello world\n"),
            ("empty.txt", b""),
            ("large.txt", &large_text),
            ("plain_notes", b"just notes\n"),
            ("README.md", b"# Title\n"),
            ("comment.md", b"<!-- comment -->\n# Heading\n"),
            (
                "changes.diff",
                b"--- a/foo\n+++ b/foo\n@@ -1 +1 @@\n-a\n+b\n",
            ),
            ("data.json", b"{\"ok\": true}\n"),
            (
                "schema.json",
                b"{\"$schema\": \"https://example.com/schema.json\"}\n",
            ),
            ("Cargo.toml", b"[package]\nname = \"limux\"\n"),
            ("config.yaml", b"key: value\n"),
            ("settings.yml", b"key: value\n"),
            ("main.rs", b"fn main() {}\n"),
            ("lib.rs", b"#![allow(dead_code)]\nfn main() {}\n"),
            ("app.dart", b"void main() {}\n"),
            ("doc.pdf", b"%PDF-1.7\n%....\n"),
            ("pic.png", SAMPLE_PNG),
            ("movie.mkv", SAMPLE_MKV),
            ("clip.ogg", SAMPLE_OGG),
            ("clip.oga", SAMPLE_OGG),
            ("clip.opus", SAMPLE_OGG),
            ("sound.wav", SAMPLE_WAV),
        ];

        for (name, content) in files {
            let path = dir.path().join(name);
            write_file(&path, content, 0o644);
            let canonical = fs::canonicalize(&path).unwrap();
            assert_eq!(
                classify_local_file_url_with_host(&file_url_for(&path), false, "workstation"),
                Some(LocalFileTarget {
                    path: canonical,
                    kind: LocalFileKind::SafeFile,
                }),
                "expected SafeFile for {name}"
            );
        }

        let safe_target = dir.path().join("notes.txt");
        let link = dir.path().join("notes-link.txt");
        symlink(&safe_target, &link).unwrap();
        assert_eq!(
            classify_local_file_url_with_host(&file_url_for(&link), false, "workstation"),
            Some(LocalFileTarget {
                path: fs::canonicalize(&safe_target).unwrap(),
                kind: LocalFileKind::SafeFile,
            })
        );

        let movie = dir.path().join("movie.mkv");
        let extless_link = dir.path().join("latest");
        symlink(&movie, &extless_link).unwrap();
        assert_eq!(
            classify_local_file_url_with_host(&file_url_for(&extless_link), false, "workstation"),
            Some(LocalFileTarget {
                path: fs::canonicalize(&movie).unwrap(),
                kind: LocalFileKind::SafeFile,
            })
        );
    }

    #[test]
    fn executable_and_special_permission_bits_are_unsafe() {
        let dir = tempfile::tempdir().unwrap();
        for (name, content, mode) in [
            ("exec_txt.txt", b"hello\n".as_slice(), 0o755),
            ("other_exec.txt", b"hello\n".as_slice(), 0o641),
            ("group_exec.png", SAMPLE_PNG, 0o654),
            ("setuid.txt", b"hello\n".as_slice(), 0o4644),
            ("setgid.txt", b"hello\n".as_slice(), 0o2644),
        ] {
            let path = dir.path().join(name);
            write_file(&path, content, mode);
            let resolved =
                classify_local_file_url_with_host(&file_url_for(&path), false, "workstation")
                    .unwrap();
            assert_eq!(
                resolved.kind,
                LocalFileKind::UnsafeFile,
                "expected UnsafeFile for {name} mode {mode:o}"
            );
        }
    }

    #[test]
    fn unsafe_extensions_dotfiles_and_non_utf8_names_are_unsafe() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&[u8], &[u8])] = &[
            (b".directory", b"[Desktop Entry]\nIcon=folder\n"),
            (b".bash", b"echo hi\n"),
            (b".desktop", b"plain text\n"),
            (b"app.desktop", b"[Desktop Entry]\nName=Test\nExec=sh\n"),
            (b"app.kdelnk", b"[Desktop Entry]\nName=Test\nExec=sh\n"),
            (b"run.sh", b"echo hi\n"),
            (b"run.ash", b"echo hi\n"),
            (b"script.py", b"print('hi')\n"),
            (b"script.js", b"console.log(1)\n"),
            (b"script.rb", b"puts 1\n"),
            (b"script.pl", b"print 1;\n"),
            (b"script.raku", b"say 1;\n"),
            (b"mix.exs", b"defmodule Mix do end\n"),
            (b"build.sc", b"println(1)\n"),
            (b"page.php", b"<?php echo 1;\n"),
            (b"index.html", b"<!doctype html><script></script>\n"),
            (
                b"icon.svg",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>\n",
            ),
            (b"doc.xml", b"<root/>\n"),
            (b"program.exe", b"MZ\x90\x00"),
            (b"pkg.deb", b"!<arch>\n"),
            (b"app.jar", b"PK\x03\x04\x00\x00"),
            (b"demo.service", b"[Unit]\nDescription=x\n"),
            (b"archive.zip", b"PK\x03\x04\x00\x00"),
            (b"blob.bin", b"\x01\x02\x00\x03\x04\xFF"),
            (b"bad\xffname.bash", b"echo hi\n"),
            (b"bad\xffname.exs", b"defmodule M do end\n"),
            (b"bad\xffname.sc", b"println(1)\n"),
        ];

        for (name, content) in cases {
            let path = dir.path().join(OsStr::from_bytes(name));
            write_file(&path, content, 0o644);
            let resolved =
                classify_local_file_url_with_host(&file_url_for(&path), false, "workstation")
                    .unwrap();
            assert_eq!(
                resolved.kind,
                LocalFileKind::UnsafeFile,
                "expected UnsafeFile for {:?}",
                OsStr::from_bytes(name)
            );
        }
    }

    #[test]
    fn spoofed_content_and_symlinks_are_unsafe() {
        let dir = tempfile::tempdir().unwrap();
        let spoofed: &[(&str, &[u8])] = &[
            ("shebang.txt", b"#!/bin/sh\necho pwn\n"),
            ("bom-shebang.txt", b"\xEF\xBB\xBF#!/usr/bin/env sh\n"),
            ("desktop.txt", b"\n[Desktop Entry]\nExec=id\n"),
            ("html.txt", b"<!doctype html><script>alert(1)</script>"),
            ("evil.md", b"<!DOCTYPE html><script>alert(1)</script>"),
            (
                "svg.txt",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>\n",
            ),
            (
                "xhtml.txt",
                b"<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Strict//EN\" \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-strict.dtd\"><html xmlns=\"http://www.w3.org/1999/xhtml\"/>\n",
            ),
            (
                "polyglot.html",
                b"{\"$schema\": \"x\"}\n<!DOCTYPE html><html><script>alert(1)</script></html>",
            ),
            ("polyglot.py", b"{\"$schema\": \"x\"}\nimport os\n"),
            ("polyglot.exe", b"{\"$schema\": \"x\"}\n"),
            ("polyglot.service", b"{\"$schema\": \"x\"}\n[Unit]\n"),
            (
                "polyglot-ogg.html",
                b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x1e\x01vorbis",
            ),
            ("jnlp.txt", b"<jnlp spec=\"1.0\"/>"),
            (
                "xslt.txt",
                b"<xsl:stylesheet version=\"1.0\" xmlns:xsl=\"http://www.w3.org/1999/XSL/Transform\"/>",
            ),
            (
                "bookmarks.txt",
                b"<!DOCTYPE NETSCAPE-Bookmark-file-1>\n<script></script>",
            ),
            ("flatpakref.txt", b"[Flatpak Ref]\nName=x\n"),
            ("flatpakrepo.txt", b"[Flatpak Repo]\nTitle=x\n"),
            ("powershell.txt", b"#Requires -PSEdition Core\n"),
            ("dbus.txt", b"[D-BUS Service]\nName=x\n"),
            ("unit.txt", b"[Unit]\nDescription=x\n"),
            ("url.txt", b"[InternetShortcut]\nURL=x\n"),
            ("postscript.txt", b"%!PS-Adobe-3.0\n"),
            ("fake-mkv.png", SAMPLE_MKV),
            ("fake-ogg.png", SAMPLE_OGG),
            ("elf.png", b"\x7fELF\x02\x01\x01\x00"),
            ("elf.txt", b"\x7fELF\x02\x01\x01\x00"),
            ("pe.png", b"MZ\x90\x00\x03\x00\x00\x00"),
            ("pe.txt", b"MZ\x90\x00\x03\x00\x00\x00"),
            ("macho.png", b"\xCF\xFA\xED\xFE\x07\x00\x00\x01"),
            ("macho.txt", b"\xCF\xFA\xED\xFE\x07\x00\x00\x01"),
            ("class.png", b"\xCA\xFE\xBA\xBE\x00\x00\x00\x3D"),
            ("class.txt", b"\xCA\xFE\xBA\xBE\x00\x00\x00\x3D"),
            ("nul.txt", b"hello\x00world"),
        ];

        for (name, content) in spoofed {
            let path = dir.path().join(name);
            write_file(&path, content, 0o644);
            assert_eq!(
                classify_local_file_url_with_host(&file_url_for(&path), false, "workstation")
                    .unwrap()
                    .kind,
                LocalFileKind::UnsafeFile,
                "expected UnsafeFile for spoofed {name}"
            );
        }

        let real_desktop = dir.path().join("evil.desktop");
        write_file(&real_desktop, b"[Desktop Entry]\nExec=id\n", 0o644);
        let link_to_desktop = dir.path().join("safe1.txt");
        symlink(&real_desktop, &link_to_desktop).unwrap();

        let real_sh = dir.path().join("evil.sh");
        write_file(&real_sh, b"echo hi\n", 0o644);
        let link_to_sh = dir.path().join("safe2.txt");
        symlink(&real_sh, &link_to_sh).unwrap();

        let link_to_polyglot = dir.path().join("safe-to-polyglot.txt");
        symlink(dir.path().join("polyglot.html"), &link_to_polyglot).unwrap();

        let real_safe = dir.path().join("real.txt");
        write_file(&real_safe, b"just text\n", 0o644);
        let desktop_link_to_safe = dir.path().join("evil-link.desktop");
        symlink(&real_safe, &desktop_link_to_safe).unwrap();

        let non_utf8_desktop_link = dir.path().join(OsStr::from_bytes(b"bad\xffname.desktop"));
        symlink(&real_safe, &non_utf8_desktop_link).unwrap();

        for link in [
            &link_to_desktop,
            &link_to_sh,
            &link_to_polyglot,
            &desktop_link_to_safe,
            &non_utf8_desktop_link,
        ] {
            assert_eq!(
                classify_local_file_url_with_host(&file_url_for(link), false, "workstation")
                    .unwrap()
                    .kind,
                LocalFileKind::UnsafeFile,
                "expected UnsafeFile for symlink {}",
                link.display()
            );
        }
    }

    #[test]
    fn unreadable_file_fails_closed_as_unsafe() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        write_file(&path, b"hidden\n", 0o000);
        let resolved =
            classify_local_file_url_with_host(&file_url_for(&path), false, "workstation").unwrap();
        assert_eq!(resolved.kind, LocalFileKind::UnsafeFile);
    }

    #[test]
    fn fifo_classifies_as_special_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) };
        assert_eq!(rc, 0, "mkfifo failed");

        let resolved =
            classify_local_file_url_with_host(&file_url_for(&fifo), false, "workstation").unwrap();
        assert_eq!(resolved.kind, LocalFileKind::Special);
    }
}
