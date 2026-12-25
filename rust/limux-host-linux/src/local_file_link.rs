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

const BLOCKED_URI_SCHEMES: &[&str] = &[
    "about",
    "blob",
    "cid",
    "data",
    "file",
    "ftp",
    "ftps",
    "geo",
    "git",
    "http",
    "https",
    "irc",
    "ircs",
    "javascript",
    "magnet",
    "mailto",
    "mid",
    "news",
    "nfs",
    "sftp",
    "smb",
    "sms",
    "ssh",
    "tel",
    "telnet",
    "urn",
    "vbscript",
    "ws",
    "wss",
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

fn is_file_url(url: &str) -> bool {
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

pub fn classify_local_link(raw: &str, cwd: Option<&Path>, is_ssh: bool) -> Option<LocalFileTarget> {
    if is_ssh {
        return None;
    }
    let home_dir = (raw.starts_with('~') || raw.starts_with("$HOME"))
        .then(dirs::home_dir)
        .flatten();
    classify_local_link_with_context(raw, cwd, is_ssh, &glib::host_name(), home_dir.as_deref())
}

fn classify_local_link_with_context(
    raw: &str,
    cwd: Option<&Path>,
    is_ssh: bool,
    local_hostname: &str,
    home_dir: Option<&Path>,
) -> Option<LocalFileTarget> {
    if is_ssh {
        return None;
    }
    if is_file_url(raw) {
        let path = parse_local_file_url(raw, local_hostname)?;
        return classify_local_path(&path);
    }
    resolve_plain_local_path(raw, cwd, home_dir)
}

fn resolve_plain_local_path(
    raw: &str,
    cwd: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<LocalFileTarget> {
    if raw.is_empty()
        || raw.bytes().any(|b| b.is_ascii_control())
        || raw.trim_end_matches(' ').is_empty()
    {
        return None;
    }
    let cwd = cwd.filter(|dir| dir.is_absolute());
    let home_dir = home_dir.filter(|dir| dir.is_absolute());
    let mut git_root = None;
    for spelling in plain_path_spellings(raw) {
        if looks_like_uri_or_host_port(spelling) {
            continue;
        }
        for candidate in strip_line_col_candidates(spelling) {
            if let Some(target) = resolve_candidate_path(candidate, cwd, home_dir, &mut git_root) {
                return Some(target);
            }
        }
    }
    None
}

fn looks_like_uri_or_host_port(s: &str) -> bool {
    let s = s.trim_start();
    if s.starts_with("//") || is_bare_localhost_port(s) {
        return true;
    }
    if let Some((scheme, rest)) = s.split_once(':') {
        if is_rfc3986_scheme(scheme) {
            return rest.starts_with("//")
                || BLOCKED_URI_SCHEMES
                    .iter()
                    .any(|&blocked| scheme.eq_ignore_ascii_case(blocked))
                || !is_line_col_suffix(rest);
        }
    }
    false
}

fn is_bare_localhost_port(s: &str) -> bool {
    const LOCALHOST_SUFFIX: &str = ".localhost";
    let Some((host, rest)) = s.split_once(':') else {
        return false;
    };
    if host.is_empty()
        || host.starts_with('.')
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return false;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    let is_localhost = host.eq_ignore_ascii_case("localhost")
        || (host.len() > LOCALHOST_SUFFIX.len()
            && host[host.len() - LOCALHOST_SUFFIX.len()..].eq_ignore_ascii_case(LOCALHOST_SUFFIX));
    if !is_localhost {
        return false;
    }
    let port = rest.split(['/', '?', '#', ':']).next().unwrap_or("");
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
}

fn is_rfc3986_scheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn plain_path_spellings(raw: &str) -> impl Iterator<Item = &str> {
    let trimmed = raw.trim_end_matches(' ');
    let has_trailing_spaces = trimmed.len() < raw.len();
    let depunctuated = has_trailing_spaces
        .then(|| {
            let stem = trimmed.strip_suffix(['.', ','])?;
            let valid = !stem.is_empty()
                && (!trimmed.ends_with('.') || (!stem.ends_with('/') && !stem.ends_with('.')));
            valid.then_some(stem)
        })
        .flatten();
    [
        Some(raw),
        has_trailing_spaces.then_some(trimmed),
        depunctuated,
    ]
    .into_iter()
    .flatten()
}

fn is_u32_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u32>().is_ok()
}

fn is_positive_u32(s: &str) -> bool {
    is_u32_digits(s) && s.bytes().any(|b| b != b'0')
}

fn is_line_col_suffix(rest: &str) -> bool {
    is_positive_u32(rest)
        || rest
            .split_once(':')
            .is_some_and(|(line, col)| is_positive_u32(line) && is_u32_digits(col))
}

fn strip_line_col_candidates(spelling: &str) -> impl Iterator<Item = &str> {
    let line_col_base = spelling.rsplit_once(':').and_then(|(head, col)| {
        if !is_u32_digits(col) {
            return None;
        }
        let (base, line) = head.rsplit_once(':')?;
        (!base.is_empty() && is_positive_u32(line)).then_some(base)
    });
    let line_base = spelling
        .rsplit_once(':')
        .and_then(|(base, line)| (!base.is_empty() && is_positive_u32(line)).then_some(base));
    [Some(spelling), line_col_base, line_base]
        .into_iter()
        .flatten()
}

fn match_prefixed_path(
    candidate: &str,
    prefix: &str,
    base: Option<&Path>,
) -> Option<Option<PathBuf>> {
    if candidate == prefix {
        return Some(base.map(Path::to_path_buf));
    }
    let rest = candidate.strip_prefix(prefix)?.strip_prefix('/')?;
    if rest.starts_with('/') {
        return Some(None);
    }
    Some(base.map(|dir| dir.join(rest)))
}

fn is_dot_relative(s: &str) -> bool {
    matches!(s, "." | "..") || s.starts_with("./") || s.starts_with("../")
}

fn resolve_candidate_path(
    candidate: &str,
    cwd: Option<&Path>,
    home_dir: Option<&Path>,
    git_root: &mut Option<Option<PathBuf>>,
) -> Option<LocalFileTarget> {
    if candidate.starts_with('/') {
        return classify_local_path(Path::new(candidate));
    }
    for (prefix, base) in [("~", home_dir), ("$HOME", home_dir), ("$PWD", cwd)] {
        if let Some(expanded) = match_prefixed_path(candidate, prefix, base) {
            return expanded.and_then(|path| classify_local_path(&path));
        }
    }

    let cwd = cwd?;
    if let Some(target) = classify_local_path(&cwd.join(candidate)) {
        return Some(target);
    }
    if !is_dot_relative(candidate) {
        if let Some(root) = cached_git_root(cwd, git_root) {
            if let Some(target) = classify_local_path(&root.join(candidate)) {
                return Some(target);
            }
        }
    }
    let diff_rel = strip_git_diff_prefix(candidate)?;
    if let Some(target) = classify_local_path(&cwd.join(diff_rel)) {
        return Some(target);
    }
    cached_git_root(cwd, git_root).and_then(|root| classify_local_path(&root.join(diff_rel)))
}

fn cached_git_root<'a>(cwd: &Path, cache: &'a mut Option<Option<PathBuf>>) -> Option<&'a Path> {
    cache
        .get_or_insert_with(|| find_git_root_ancestor(cwd))
        .as_deref()
}

fn find_git_root_ancestor(cwd: &Path) -> Option<PathBuf> {
    for ancestor in cwd.ancestors() {
        if fs::symlink_metadata(ancestor.join(".git")).is_ok() {
            return (ancestor != cwd).then(|| ancestor.to_path_buf());
        }
    }
    None
}

fn strip_git_diff_prefix(candidate: &str) -> Option<&str> {
    let rest = candidate
        .strip_prefix("a/")
        .or_else(|| candidate.strip_prefix("b/"))?;
    (!rest.is_empty() && !rest.starts_with('/') && !is_dot_relative(rest)).then_some(rest)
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

    fn classify_local_file_url_with_host(
        url: &str,
        is_ssh: bool,
        local_hostname: &str,
    ) -> Option<LocalFileTarget> {
        classify_local_link_with_context(url, None, is_ssh, local_hostname, None)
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

    fn classify_plain(
        raw: &str,
        cwd: Option<&Path>,
        home_dir: Option<&Path>,
    ) -> Option<LocalFileTarget> {
        classify_local_link_with_context(raw, cwd, false, "workstation", home_dir)
    }

    #[test]
    fn classifies_absolute_and_expanded_plain_paths() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        let spaced = dir.path().join("my folder");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&spaced).unwrap();

        let home_notes = home.join("notes.txt");
        let cwd_notes = cwd.join("notes.txt");
        let spaced_notes = spaced.join("notes.txt");
        let link = dir.path().join("notes-link.txt");
        write_file(&home_notes, b"home\n", 0o644);
        write_file(&cwd_notes, b"cwd\n", 0o644);
        write_file(&spaced_notes, b"spaced\n", 0o644);
        symlink(&cwd_notes, &link).unwrap();

        let expected = |path: &Path, kind| {
            Some(LocalFileTarget {
                path: fs::canonicalize(path).unwrap(),
                kind,
            })
        };

        assert_eq!(
            classify_plain("/", None, None),
            Some(LocalFileTarget {
                path: PathBuf::from("/"),
                kind: LocalFileKind::Directory,
            })
        );
        assert_eq!(
            classify_plain(&spaced_notes.to_string_lossy(), None, None),
            expected(&spaced_notes, LocalFileKind::SafeFile)
        );
        assert_eq!(
            classify_plain(&spaced.to_string_lossy(), None, None),
            expected(&spaced, LocalFileKind::Directory)
        );
        assert_eq!(
            classify_plain(&link.to_string_lossy(), None, None),
            expected(&cwd_notes, LocalFileKind::SafeFile)
        );

        assert_eq!(
            classify_local_link("/", None, false),
            Some(LocalFileTarget {
                path: PathBuf::from("/"),
                kind: LocalFileKind::Directory,
            })
        );
        assert_eq!(classify_local_link("/", None, true), None);

        for (raw, target) in [
            ("~", expected(&home, LocalFileKind::Directory)),
            ("~/", expected(&home, LocalFileKind::Directory)),
            (
                "~/notes.txt",
                expected(&home_notes, LocalFileKind::SafeFile),
            ),
            (
                "~/notes.txt:42",
                expected(&home_notes, LocalFileKind::SafeFile),
            ),
            ("$HOME", expected(&home, LocalFileKind::Directory)),
            ("$HOME/", expected(&home, LocalFileKind::Directory)),
            (
                "$HOME/notes.txt",
                expected(&home_notes, LocalFileKind::SafeFile),
            ),
            (
                "$HOME/notes.txt:42",
                expected(&home_notes, LocalFileKind::SafeFile),
            ),
            (
                "$HOME/notes.txt.   ",
                expected(&home_notes, LocalFileKind::SafeFile),
            ),
            ("$PWD", expected(&cwd, LocalFileKind::Directory)),
            ("$PWD/", expected(&cwd, LocalFileKind::Directory)),
            (
                "$PWD/notes.txt",
                expected(&cwd_notes, LocalFileKind::SafeFile),
            ),
            (
                "$PWD/notes.txt:42",
                expected(&cwd_notes, LocalFileKind::SafeFile),
            ),
        ] {
            assert_eq!(
                classify_plain(raw, Some(&cwd), Some(&home)),
                target,
                "failed for {raw}"
            );
        }

        // Literal `cwd/~/notes.txt` must not be used when `home_dir` is unavailable,
        // and `~user/notes.txt` must not expand to `home_dir`.
        fs::create_dir_all(cwd.join("~")).unwrap();
        write_file(&cwd.join("~/notes.txt"), b"literal tilde\n", 0o644);
        assert_eq!(classify_plain("~/notes.txt", Some(&cwd), None), None);
        assert_eq!(
            classify_plain("~user/notes.txt", Some(&cwd), Some(&home)),
            None
        );

        // Missing, empty, or relative home/cwd must not fall back to host env.
        for bad_home in [None, Some(Path::new("")), Some(Path::new("home"))] {
            for raw in ["~", "~/notes.txt", "$HOME/notes.txt"] {
                assert_eq!(
                    classify_plain(raw, Some(&cwd), bad_home),
                    None,
                    "home={bad_home:?} raw={raw}"
                );
            }
        }
        for raw in ["$PWD", "$PWD/notes.txt", "notes.txt", "./notes.txt"] {
            assert_eq!(classify_plain(raw, None, Some(&home)), None, "{raw}");
            assert_eq!(
                classify_plain(raw, Some(Path::new("work")), Some(&home)),
                None,
                "relative cwd should refuse {raw}"
            );
        }

        // Guard against Path::join replacing the base when rest starts with '/'.
        let abs_tail = fs::canonicalize(&spaced_notes).unwrap();
        let abs_tail = abs_tail.strip_prefix("/").unwrap().to_string_lossy();
        for prefix in ["~", "$HOME", "$PWD"] {
            for slashes in ["//", "///"] {
                let escaped = format!("{prefix}{slashes}{abs_tail}");
                assert_eq!(
                    classify_plain(&escaped, Some(&cwd), Some(&home)),
                    None,
                    "should reject root-escaping prefix in {escaped}"
                );
            }
        }
    }

    #[test]
    fn classifies_relative_and_spaced_plain_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cwd = root.join("project");
        fs::create_dir_all(cwd.join(".config")).unwrap();
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::create_dir_all(cwd.join("my folder")).unwrap();

        let sibling = root.join("sibling.txt");
        let dot_config = cwd.join(".config/app.toml");
        let src_main = cwd.join("src/main.rs");
        let readme = cwd.join("README.md");
        let spaced = cwd.join("my folder/notes.txt");
        let notes = cwd.join("notes.txt");

        write_file(&sibling, b"sibling\n", 0o644);
        write_file(&dot_config, b"key = true\n", 0o644);
        write_file(&src_main, b"fn main() {}\n", 0o644);
        write_file(&readme, b"# Readme\n", 0o644);
        write_file(&spaced, b"hello\n", 0o644);
        write_file(&notes, b"notes\n", 0o644);

        for (raw, expected_path, expected_kind) in [
            ("./notes.txt", notes.as_path(), LocalFileKind::SafeFile),
            ("../sibling.txt", sibling.as_path(), LocalFileKind::SafeFile),
            (
                ".config/app.toml",
                dot_config.as_path(),
                LocalFileKind::SafeFile,
            ),
            ("src/main.rs", src_main.as_path(), LocalFileKind::SafeFile),
            ("README.md", readme.as_path(), LocalFileKind::SafeFile),
            (
                "./my folder/notes.txt",
                spaced.as_path(),
                LocalFileKind::SafeFile,
            ),
            (".", cwd.as_path(), LocalFileKind::Directory),
            ("..", root, LocalFileKind::Directory),
        ] {
            assert_eq!(
                classify_plain(raw, Some(&cwd), None),
                Some(LocalFileTarget {
                    path: fs::canonicalize(expected_path).unwrap(),
                    kind: expected_kind,
                }),
                "failed for {raw}"
            );
        }
    }

    #[test]
    fn strips_line_and_col_suffixes_with_literal_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::create_dir_all(cwd.join("my folder")).unwrap();

        let src_main = cwd.join("src/main.rs");
        let readme = cwd.join("README.md");
        let spaced = cwd.join("my folder/notes.txt");
        let report_plain = cwd.join("report");
        let report_literal = cwd.join("report:42");
        let report_ten = cwd.join("report:10");
        let other_ten = cwd.join("other:10");

        write_file(&src_main, b"fn main() {}\n", 0o644);
        write_file(&readme, b"# Readme\n", 0o644);
        write_file(&spaced, b"hello\n", 0o644);
        write_file(&report_plain, b"plain\n", 0o644);
        write_file(&report_literal, b"literal\n", 0o644);
        write_file(&report_ten, b"ten\n", 0o644);
        write_file(&other_ten, b"other ten\n", 0o644);

        let spaced_with_pos = format!("{}:5:3", spaced.to_string_lossy());
        for (raw, expected) in [
            ("src/main.rs:42", src_main.as_path()),
            ("src/main.rs:42:10", src_main.as_path()),
            ("src/main.rs:42:0", src_main.as_path()),
            ("README.md:10", readme.as_path()),
            ("README.md:42:10", readme.as_path()),
            ("README.md:42:10.   ", readme.as_path()),
            (spaced_with_pos.as_str(), spaced.as_path()),
            ("report:42", report_literal.as_path()),
            ("report:10:20", report_plain.as_path()),
            ("other:10:20", other_ten.as_path()),
        ] {
            assert_eq!(
                classify_plain(raw, Some(cwd), None),
                Some(LocalFileTarget {
                    path: fs::canonicalize(expected).unwrap(),
                    kind: LocalFileKind::SafeFile,
                }),
                "failed for {raw}"
            );
        }

        // Bare `report:0` is blocked as a non-line-col suffix before disk probing;
        // `./report:0` is not stripped and opens only if the literal file exists.
        assert_eq!(classify_plain("report:0", Some(cwd), None), None);
        assert_eq!(classify_plain("./report:0", Some(cwd), None), None);
        assert_eq!(classify_plain(":42", Some(cwd), None), None);
        let report_zero = cwd.join("report:0");
        write_file(&report_zero, b"zero\n", 0o644);
        assert_eq!(
            classify_plain("./report:0", Some(cwd), None),
            Some(LocalFileTarget {
                path: fs::canonicalize(&report_zero).unwrap(),
                kind: LocalFileKind::SafeFile,
            })
        );
    }

    #[test]
    fn handles_trailing_eol_spaces_and_punctuation() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let sub = cwd.join("sub");
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::create_dir_all(&sub).unwrap();

        let notes = cwd.join("notes.txt");
        let src_main = cwd.join("src/main.rs");
        let spacey = cwd.join("spacey ");
        let dotty = cwd.join("dotty.");
        write_file(&notes, b"notes\n", 0o644);
        write_file(&src_main, b"fn main() {}\n", 0o644);
        write_file(&spacey, b"spacey\n", 0o644);
        write_file(&dotty, b"dotty\n", 0o644);

        for (raw, expected, kind) in [
            ("./notes.txt   ", notes.as_path(), LocalFileKind::SafeFile),
            ("./notes.txt.   ", notes.as_path(), LocalFileKind::SafeFile),
            (
                "src/main.rs:42.   ",
                src_main.as_path(),
                LocalFileKind::SafeFile,
            ),
            (
                "src/main.rs,   ",
                src_main.as_path(),
                LocalFileKind::SafeFile,
            ),
            ("spacey ", spacey.as_path(), LocalFileKind::SafeFile),
            ("dotty.   ", dotty.as_path(), LocalFileKind::SafeFile),
            (".   ", cwd, LocalFileKind::Directory),
            ("..   ", cwd.parent().unwrap(), LocalFileKind::Directory),
            ("./.   ", cwd, LocalFileKind::Directory),
            ("sub/..   ", cwd, LocalFileKind::Directory),
        ] {
            assert_eq!(
                classify_plain(raw, Some(cwd), None),
                Some(LocalFileTarget {
                    path: fs::canonicalize(expected).unwrap(),
                    kind,
                }),
                "failed for {raw:?}"
            );
        }

        // Literal trailing punctuation without EOL spaces should not be stripped.
        assert_eq!(classify_plain("./notes.txt.", Some(cwd), None), None);
        assert_eq!(classify_plain("src/main.rs,", Some(cwd), None), None);
    }

    #[test]
    fn falls_back_to_nearest_ancestor_git_root_for_bare_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let sub = repo.join("crates/app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        let repo_main = repo.join("src/main.rs");
        let repo_notes = repo.join("notes.txt");
        write_file(&repo_main, b"fn main() {}\n", 0o644);
        write_file(&repo_notes, b"root notes\n", 0o644);

        for raw in ["src/main.rs", "src/main.rs:42"] {
            assert_eq!(
                classify_plain(raw, Some(&sub), None),
                Some(LocalFileTarget {
                    path: fs::canonicalize(&repo_main).unwrap(),
                    kind: LocalFileKind::SafeFile,
                }),
                "failed for {raw}"
            );
        }
        // Explicit dot-relative paths stay anchored to cwd.
        assert_eq!(classify_plain("./notes.txt", Some(&sub), None), None);
        assert_eq!(classify_plain("../notes.txt", Some(&sub), None), None);

        // Worktree/submodule `.git` file is also recognized as a repo root.
        let worktree = dir.path().join("worktree");
        let wt_sub = worktree.join("pkg/sub");
        fs::create_dir_all(worktree.join("src")).unwrap();
        fs::create_dir_all(&wt_sub).unwrap();
        write_file(&worktree.join(".git"), b"gitdir: /elsewhere\n", 0o644);
        let wt_lib = worktree.join("src/lib.rs");
        write_file(&wt_lib, b"pub fn ok() {}\n", 0o644);
        assert_eq!(
            classify_plain("src/lib.rs:3", Some(&wt_sub), None),
            Some(LocalFileTarget {
                path: fs::canonicalize(&wt_lib).unwrap(),
                kind: LocalFileKind::SafeFile,
            })
        );

        // Nested repos stop at the inner `.git`.
        let inner = repo.join("inner");
        let inner_sub = inner.join("sub");
        fs::create_dir_all(inner.join(".git")).unwrap();
        fs::create_dir_all(inner.join("src")).unwrap();
        fs::create_dir_all(&inner_sub).unwrap();
        let inner_lib = inner.join("src/lib.rs");
        write_file(&inner_lib, b"pub fn inner() {}\n", 0o644);
        assert_eq!(
            classify_plain("src/lib.rs", Some(&inner_sub), None),
            Some(LocalFileTarget {
                path: fs::canonicalize(&inner_lib).unwrap(),
                kind: LocalFileKind::SafeFile,
            })
        );
        assert_eq!(classify_plain("notes.txt", Some(&inner_sub), None), None);
        assert_eq!(classify_plain("notes.txt", Some(&inner), None), None);

        // A dangling `.git` symlink still stops ancestor lookup (symlink_metadata).
        let dangling_repo = repo.join("dangling");
        let dangling_sub = dangling_repo.join("sub");
        fs::create_dir_all(&dangling_sub).unwrap();
        symlink(
            dir.path().join("missing-gitdir"),
            dangling_repo.join(".git"),
        )
        .unwrap();
        assert_eq!(classify_plain("notes.txt", Some(&dangling_sub), None), None);
    }

    #[test]
    fn handles_git_diff_prefixes_safely() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(sub.join("a")).unwrap();

        let repo_main = repo.join("src/main.rs");
        let sub_notes = sub.join("notes.txt");
        let real_a_notes = sub.join("a/notes.txt");
        write_file(&repo_main, b"fn main() {}\n", 0o644);
        write_file(&sub_notes, b"sub\n", 0o644);
        write_file(&real_a_notes, b"real a\n", 0o644);

        for raw in ["a/src/main.rs", "b/src/main.rs", "a/src/main.rs:12:4"] {
            assert_eq!(
                classify_plain(raw, Some(&sub), None),
                Some(LocalFileTarget {
                    path: fs::canonicalize(&repo_main).unwrap(),
                    kind: LocalFileKind::SafeFile,
                }),
                "failed for {raw}"
            );
        }
        assert_eq!(
            classify_plain("a/notes.txt", Some(&sub), None),
            Some(LocalFileTarget {
                path: fs::canonicalize(&real_a_notes).unwrap(),
                kind: LocalFileKind::SafeFile,
            })
        );
        assert_eq!(
            classify_plain("b/notes.txt", Some(&sub), None),
            Some(LocalFileTarget {
                path: fs::canonicalize(&sub_notes).unwrap(),
                kind: LocalFileKind::SafeFile,
            })
        );

        // When directory `a/` genuinely exists under cwd it opens normally;
        // when it does not exist, `a/` and `b/` must not strip to cwd itself.
        assert_eq!(
            classify_plain("a/", Some(&sub), None),
            Some(LocalFileTarget {
                path: fs::canonicalize(sub.join("a")).unwrap(),
                kind: LocalFileKind::Directory,
            })
        );
        let abs_tail = fs::canonicalize(&repo_main).unwrap();
        let abs_tail = abs_tail.strip_prefix("/").unwrap().to_string_lossy();
        let repo_notes = repo.join("notes.txt");
        let repo_only = repo.join("repo_only.txt");
        let outside_notes = dir.path().join("outside.txt");
        write_file(&repo_notes, b"repo notes\n", 0o644);
        write_file(&repo_only, b"repo only\n", 0o644);
        write_file(&outside_notes, b"outside\n", 0o644);
        for rejected in [
            "a/".to_string(),
            "b/".to_string(),
            "a/.".to_string(),
            "a/..".to_string(),
            "b/.".to_string(),
            "b/..".to_string(),
            "a/.,   ".to_string(),
            "a/./notes.txt".to_string(),
            "a/../outside.txt".to_string(),
            format!("a//{abs_tail}"),
            format!("b//{abs_tail}"),
        ] {
            assert_eq!(
                classify_plain(&rejected, Some(&repo), None),
                None,
                "should reject {rejected:?} from repo"
            );
        }
        assert_eq!(
            classify_plain("a/./notes.txt", Some(&sub), None),
            Some(LocalFileTarget {
                path: fs::canonicalize(&real_a_notes).unwrap(),
                kind: LocalFileKind::SafeFile,
            })
        );
        for rejected in [
            "a/./repo_only.txt".to_string(),
            "a/../outside.txt".to_string(),
            "b/./notes.txt".to_string(),
            format!("a//{abs_tail}"),
            format!("b//{abs_tail}"),
        ] {
            assert_eq!(
                classify_plain(&rejected, Some(&sub), None),
                None,
                "should reject {rejected:?} from sub"
            );
        }

        // Outside a git repo, `b/` still strips to a real sibling file under cwd.
        let plain_dir = dir.path().join("nogit");
        fs::create_dir_all(&plain_dir).unwrap();
        let plain_notes = plain_dir.join("notes.txt");
        write_file(&plain_notes, b"plain\n", 0o644);
        assert_eq!(
            classify_plain("b/notes.txt", Some(&plain_dir), None),
            Some(LocalFileTarget {
                path: fs::canonicalize(&plain_notes).unwrap(),
                kind: LocalFileKind::SafeFile,
            })
        );
    }

    #[test]
    fn rejects_ssh_rejected_file_urls_schemes_and_host_ports() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();

        let notes = cwd.join("notes.txt");
        let home_notes = home.join("notes.txt");
        let dot_localhost = cwd.join("foo.localhost:10");
        write_file(&notes, b"hello\n", 0o644);
        write_file(&home_notes, b"home\n", 0o644);
        write_file(&dot_localhost, b"local file\n", 0o644);

        // Create literal single-segment files matching blocked schemes/host:port.
        for decoy in [
            "mailto:user@example.com",
            "javascript:alert(1)",
            "http:8080",
            "tel:12345",
            "custom:open",
            "localhost",
            "localhost:8000",
            "localhost.",
            "localhost.:8000",
            "ftp",
            "ftp:21",
            "sftp:22",
            "file:notes.txt",
        ] {
            write_file(&cwd.join(decoy), b"decoy\n", 0o644);
        }

        let abs_notes = notes.to_string_lossy();
        for ssh_target in [
            abs_notes.as_ref(),
            "notes.txt",
            "./notes.txt",
            "~/notes.txt",
            "$HOME/notes.txt",
            "$PWD/notes.txt",
        ] {
            assert_eq!(
                classify_local_link_with_context(
                    ssh_target,
                    Some(&cwd),
                    true,
                    "workstation",
                    Some(&home),
                ),
                None,
                "SSH should refuse {ssh_target}"
            );
        }

        // Rejected file:// URLs must never fall through to plain paths.
        let double_slash_notes = format!("/{abs_notes}");
        for rejected in [
            "file://other-host/tmp/notes.txt",
            "file:///tmp/a%2Fb",
            "https://example.com",
            "slack://open",
            "file:/etc/passwd",
            "mailto:user@example.com",
            "javascript:alert(1)",
            "http:8080",
            "HTTP:8080",
            "tel:12345",
            "TEL:12345",
            "ftp:21",
            "sftp:22",
            "custom:open",
            "localhost:8000",
            "LOCALHOST:8000",
            "localhost:8000:10",
            "localhost:8000?q=1",
            "localhost:8000#frag",
            "localhost:8000.   ",
            "localhost.:8000",
            "api.localhost:8000/path",
            "foo.localhost:8000",
            "foo.localhost:8000:10",
            "foo.localhost.:8000",
            "file:notes.txt",
            "FILE:notes.txt",
            "//etc/passwd",
            double_slash_notes.as_str(),
            "./notes.txt\n",
            "./notes.txt\0",
            "   ",
            "  mailto:user@example.com",
            "  localhost:8000",
            "",
        ] {
            assert_eq!(
                classify_plain(rejected, Some(&cwd), Some(&home)),
                None,
                "should reject {rejected:?}"
            );
        }

        // Local file paths containing `.localhost` must still open.
        for valid in ["./foo.localhost:10", &dot_localhost.to_string_lossy()] {
            assert_eq!(
                classify_plain(valid, Some(&cwd), Some(&home)),
                Some(LocalFileTarget {
                    path: fs::canonicalize(&dot_localhost).unwrap(),
                    kind: LocalFileKind::SafeFile,
                }),
                "should accept {valid}"
            );
        }
    }

    #[test]
    fn unsafe_plain_paths_and_fifos_preserve_classification() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();

        let script = cwd.join("evil.sh");
        let desktop = cwd.join("app.desktop");
        let safe = cwd.join("notes.txt");
        let desktop_link = cwd.join("evil.desktop");
        let exec_notes = cwd.join("exec.txt");
        let fifo = cwd.join("pipe");

        write_file(&script, b"echo hi\n", 0o644);
        write_file(&desktop, b"[Desktop Entry]\nExec=id\n", 0o644);
        write_file(&safe, b"hello\n", 0o644);
        symlink(&safe, &desktop_link).unwrap();
        write_file(&exec_notes, b"hello\n", 0o755);

        let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);

        for (raw, expected_kind) in [
            ("./evil.sh:5", LocalFileKind::UnsafeFile),
            ("app.desktop:2", LocalFileKind::UnsafeFile),
            ("./evil.desktop:10", LocalFileKind::UnsafeFile),
            ("exec.txt:3", LocalFileKind::UnsafeFile),
            ("./pipe", LocalFileKind::Special),
        ] {
            assert_eq!(
                classify_plain(raw, Some(cwd), None).unwrap().kind,
                expected_kind,
                "unexpected kind for {raw}"
            );
        }
    }
}
