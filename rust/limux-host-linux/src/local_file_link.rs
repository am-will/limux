use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str;

use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;

use crate::app_config::FileOpenConfig;
use crate::file_editor::{self, EditorLaunchKind};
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

const BINARY_EXTENSIONS: &[&str] = &[
    "7z", "a", "appimage", "bin", "bz2", "class", "com", "deb", "dll", "dmg", "elf", "exe", "gz",
    "img", "iso", "jar", "o", "out", "pyc", "rar", "rpm", "run", "snap", "so", "tar", "war",
    "wasm", "xz", "zip", "zst",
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
pub struct FileLocation {
    pub line: u32,
    pub column: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalFileKind {
    Directory,
    SafeText,
    SafeMedia,
    UnsafeText,
    UnsafeFile,
    Special,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalFileMenuKind {
    Directory,
    OpenDefaultOnly,
    OpenInEditorOrDefault,
    OpenInEditorOnly,
    ShowInFolderOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalFileAction {
    Configured,
    DefaultApp,
    ShowInFolder,
}

pub fn menu_kind(target: &LocalFileTarget, files_config: &FileOpenConfig) -> LocalFileMenuKind {
    let resolved_editor = matches!(
        target.kind,
        LocalFileKind::SafeText | LocalFileKind::UnsafeText
    )
    .then(|| file_editor::resolve_editor_command(files_config))
    .flatten();
    menu_kind_with_editor(target, files_config, resolved_editor)
}

fn menu_kind_with_editor(
    target: &LocalFileTarget,
    files_config: &FileOpenConfig,
    resolved_editor: Option<String>,
) -> LocalFileMenuKind {
    let can_open_in_editor = matches!(
        plan_local_file_dispatch(
            target,
            LocalFileAction::Configured,
            None,
            files_config,
            resolved_editor,
        ),
        LocalFileDispatch::TerminalSplit { .. } | LocalFileDispatch::ExternalEditor { .. }
    );
    match (target.kind, can_open_in_editor) {
        (LocalFileKind::Directory, _) => LocalFileMenuKind::Directory,
        (LocalFileKind::SafeText, true) => LocalFileMenuKind::OpenInEditorOrDefault,
        (LocalFileKind::SafeText, false) | (LocalFileKind::SafeMedia, _) => {
            LocalFileMenuKind::OpenDefaultOnly
        }
        (LocalFileKind::UnsafeText, true) => LocalFileMenuKind::OpenInEditorOnly,
        (LocalFileKind::UnsafeText, false)
        | (LocalFileKind::UnsafeFile, _)
        | (LocalFileKind::Special, _) => LocalFileMenuKind::ShowInFolderOnly,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalFileTarget {
    path: PathBuf,
    kind: LocalFileKind,
    location: Option<FileLocation>,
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
        for (candidate, location) in strip_line_col_candidates(spelling) {
            if let Some(mut target) =
                resolve_candidate_path(candidate, cwd, home_dir, &mut git_root)
            {
                if target.kind != LocalFileKind::Directory {
                    target.location = location;
                }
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

fn parse_u32_digits(s: &str) -> Option<u32> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn parse_positive_u32(s: &str) -> Option<u32> {
    parse_u32_digits(s).filter(|&n| n > 0)
}

fn is_line_col_suffix(rest: &str) -> bool {
    parse_positive_u32(rest).is_some()
        || rest.split_once(':').is_some_and(|(line, col)| {
            parse_positive_u32(line).is_some() && parse_u32_digits(col).is_some()
        })
}

fn strip_line_col_candidates(spelling: &str) -> impl Iterator<Item = (&str, Option<FileLocation>)> {
    let line_col = spelling.rsplit_once(':').and_then(|(head, col_str)| {
        let col = parse_u32_digits(col_str)?;
        let (base, line_str) = head.rsplit_once(':')?;
        let line = parse_positive_u32(line_str)?;
        (!base.is_empty()).then_some((
            base,
            Some(FileLocation {
                line,
                column: (col > 0).then_some(col),
            }),
        ))
    });
    let line_only = spelling.rsplit_once(':').and_then(|(base, line_str)| {
        let line = parse_positive_u32(line_str)?;
        (!base.is_empty()).then_some((base, Some(FileLocation { line, column: None })))
    });
    [Some((spelling, None)), line_col, line_only]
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
            location: None,
        });
    }
    if !meta.is_file() {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::Special,
            location: None,
        });
    }

    let mut os_launch_blocked = (meta.permissions().mode() & EXECUTABLE_MODE_BITS) != 0
        || has_extension_in(original_path, BLOCKED_EXTENSIONS)
        || has_extension_in(&canonical, BLOCKED_EXTENSIONS)
        || filename_looks_unsafe(&canonical)
        || (original_path != canonical && filename_looks_unsafe(original_path));

    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&canonical)
    else {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::UnsafeFile,
            location: None,
        });
    };

    let fd_meta = file.metadata().ok()?;
    if !fd_meta.is_file() {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::Special,
            location: None,
        });
    }
    os_launch_blocked |= (fd_meta.permissions().mode() & EXECUTABLE_MODE_BITS) != 0;

    let mut header = Vec::new();
    if file
        .take(HEADER_READ_LIMIT as u64)
        .read_to_end(&mut header)
        .is_err()
    {
        return Some(LocalFileTarget {
            path: canonical,
            kind: LocalFileKind::UnsafeFile,
            location: None,
        });
    }

    let kind = if !os_launch_blocked {
        classify_safe_regular_file(&canonical, &header)
    } else {
        None
    }
    .unwrap_or_else(|| {
        if is_editable_text(original_path, &canonical, &header) {
            LocalFileKind::UnsafeText
        } else {
            LocalFileKind::UnsafeFile
        }
    });
    Some(LocalFileTarget {
        path: canonical,
        kind,
        location: None,
    })
}

fn filename_looks_unsafe(path: &Path) -> bool {
    let (mime, _) = gio::content_type_guess(Some(path), None);
    !gio::content_type_equals(&mime, "application/octet-stream")
        && !matches_any_mime(&mime, SAFE_TEXT_MIMES)
        && !matches_any_mime(&mime, SAFE_MEDIA_AND_PDF_MIMES)
}

fn classify_safe_regular_file(canonical_path: &Path, header: &[u8]) -> Option<LocalFileKind> {
    if has_shebang(header) || looks_like_desktop_entry(header) {
        return None;
    }

    let (combined, _) = gio::content_type_guess(Some(canonical_path), Some(header));
    let content_only =
        (!header.is_empty()).then(|| gio::content_type_guess(None::<&Path>, Some(header)).0);

    if matches_any_mime(&combined, SAFE_TEXT_MIMES) {
        if header.contains(&0) {
            return None;
        }
        let Some(sniffed) = content_only.as_deref() else {
            return Some(LocalFileKind::SafeText);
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
        return (gio::content_type_is_a(sniffed, "text/plain")
            && !is_exec
            && !is_dangerous
            && !is_blocked_html)
            .then_some(LocalFileKind::SafeText);
    }

    if matches_any_mime(&combined, SAFE_MEDIA_AND_PDF_MIMES) {
        return content_only
            .as_deref()
            .is_none_or(|sniffed| {
                matches_any_mime(sniffed, SAFE_MEDIA_AND_PDF_MIMES)
                    || is_safe_container_parent(sniffed, &combined)
            })
            .then_some(LocalFileKind::SafeMedia);
    }

    None
}

fn is_text_header(header: &[u8]) -> bool {
    if header.is_empty() {
        return true;
    }
    if header
        .iter()
        .any(|&b| (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0C)) || b == 0x7F)
    {
        return false;
    }
    match str::from_utf8(header) {
        Ok(_) => true,
        Err(err) => header.len() == HEADER_READ_LIMIT && err.error_len().is_none(),
    }
}

fn is_editable_mime(mime: &str) -> bool {
    gio::content_type_equals(mime, "application/octet-stream")
        || gio::content_type_is_a(mime, "text/plain")
        || matches_any_mime(mime, SAFE_TEXT_MIMES)
}

fn is_editable_text(original_path: &Path, canonical: &Path, header: &[u8]) -> bool {
    if !is_text_header(header)
        || has_extension_in(original_path, BINARY_EXTENSIONS)
        || has_extension_in(canonical, BINARY_EXTENSIONS)
    {
        return false;
    }
    let (combined, _) = gio::content_type_guess(Some(canonical), Some(header));
    if !is_editable_mime(&combined) {
        return false;
    }
    if original_path != canonical {
        let (orig_mime, _) = gio::content_type_guess(Some(original_path), None);
        if !is_editable_mime(&orig_mime) {
            return false;
        }
    }
    true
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

fn has_extension_in(path: &Path, extensions: &[&str]) -> bool {
    // Operate on raw Unix bytes so non-UTF-8 filenames cannot bypass checks,
    // and use rposition so dot-only names like `.directory` or `.bash` match.
    let Some(name) = path.file_name().map(OsStrExt::as_bytes) else {
        return false;
    };
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let ext = &name[dot + 1..];
    extensions
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate.as_bytes()))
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum LocalFileDispatch {
    LaunchPath(PathBuf),
    RevealInFolder(PathBuf),
    TerminalSplit {
        cwd: Option<String>,
        command: String,
    },
    ExternalEditor {
        command: String,
        path: PathBuf,
        location: Option<FileLocation>,
        unsafe_text: bool,
    },
    Noop,
}

fn resolve_split_cwd<'a>(cwd: Option<&'a Path>, path: &'a Path) -> Option<&'a str> {
    cwd.filter(|dir| dir.is_absolute() && dir.is_dir())
        .and_then(Path::to_str)
        .or_else(|| {
            path.parent()
                .filter(|dir| dir.is_absolute() && dir.is_dir())
                .and_then(Path::to_str)
        })
}

fn plan_local_file_dispatch(
    target: &LocalFileTarget,
    action: LocalFileAction,
    cwd: Option<&Path>,
    files_config: &FileOpenConfig,
    resolved_editor: Option<String>,
) -> LocalFileDispatch {
    match (target.kind, action) {
        (LocalFileKind::Directory, _) => LocalFileDispatch::LaunchPath(target.path.clone()),
        // Portal open_containing_folder calls blocking open(O_RDONLY) on the
        // target path, which would deadlock on FIFOs or touch device nodes.
        (LocalFileKind::Special, _) => target
            .path
            .parent()
            .map(|parent| LocalFileDispatch::LaunchPath(parent.to_path_buf()))
            .unwrap_or(LocalFileDispatch::Noop),
        (LocalFileKind::UnsafeFile, _)
        | (LocalFileKind::SafeMedia, LocalFileAction::ShowInFolder)
        | (LocalFileKind::SafeText, LocalFileAction::ShowInFolder)
        | (
            LocalFileKind::UnsafeText,
            LocalFileAction::ShowInFolder | LocalFileAction::DefaultApp,
        ) => LocalFileDispatch::RevealInFolder(target.path.clone()),
        (LocalFileKind::SafeMedia, LocalFileAction::Configured | LocalFileAction::DefaultApp)
        | (LocalFileKind::SafeText, LocalFileAction::DefaultApp) => {
            LocalFileDispatch::LaunchPath(target.path.clone())
        }
        (
            kind @ (LocalFileKind::SafeText | LocalFileKind::UnsafeText),
            LocalFileAction::Configured,
        ) => {
            let unsafe_text = kind == LocalFileKind::UnsafeText;
            let fallback = || {
                if unsafe_text {
                    LocalFileDispatch::RevealInFolder(target.path.clone())
                } else {
                    LocalFileDispatch::LaunchPath(target.path.clone())
                }
            };
            let Some(command) = resolved_editor else {
                return fallback();
            };
            match file_editor::resolve_launch_kind(&command, files_config.launch_mode) {
                EditorLaunchKind::TerminalSplit => {
                    if let Some(split_cmd) = file_editor::build_terminal_split_command(
                        &command,
                        &target.path,
                        target.location,
                    ) {
                        LocalFileDispatch::TerminalSplit {
                            cwd: resolve_split_cwd(cwd, &target.path).map(str::to_string),
                            command: split_cmd,
                        }
                    } else {
                        fallback()
                    }
                }
                EditorLaunchKind::External => LocalFileDispatch::ExternalEditor {
                    command,
                    path: target.path.clone(),
                    location: target.location,
                    unsafe_text,
                },
            }
        }
    }
}

pub fn open_local_target(
    parent_widget: &gtk::Widget,
    target: &LocalFileTarget,
    action: LocalFileAction,
    cwd: Option<&Path>,
    files_config: &FileOpenConfig,
    open_terminal_command: impl FnOnce(Option<&str>, &str),
) {
    let resolved_editor = matches!(
        (target.kind, action),
        (
            LocalFileKind::SafeText | LocalFileKind::UnsafeText,
            LocalFileAction::Configured
        )
    )
    .then(|| file_editor::resolve_editor_command(files_config))
    .flatten();

    match plan_local_file_dispatch(target, action, cwd, files_config, resolved_editor) {
        LocalFileDispatch::LaunchPath(path) => {
            let parent_window = parent_widget.root().and_downcast::<gtk::Window>();
            launch_path(parent_window.as_ref(), &path);
        }
        LocalFileDispatch::RevealInFolder(path) => {
            let parent_window = parent_widget.root().and_downcast::<gtk::Window>();
            reveal_in_folder(parent_window.as_ref(), &path);
        }
        LocalFileDispatch::TerminalSplit { cwd, command } => {
            open_terminal_command(cwd.as_deref(), &command);
        }
        LocalFileDispatch::ExternalEditor {
            command,
            path,
            location,
            unsafe_text,
        } => {
            let weak_parent = parent_widget.downgrade();
            let fallback_path = path.clone();
            file_editor::spawn_external_editor(&command, &path, location, cwd, move || {
                let window = weak_parent
                    .upgrade()
                    .and_then(|widget| widget.root())
                    .and_downcast::<gtk::Window>();
                if unsafe_text {
                    reveal_in_folder(window.as_ref(), &fallback_path);
                } else {
                    launch_path(window.as_ref(), &fallback_path);
                }
            });
        }
        LocalFileDispatch::Noop => {}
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

    fn target(path: PathBuf, kind: LocalFileKind) -> LocalFileTarget {
        LocalFileTarget {
            path,
            kind,
            location: None,
        }
    }

    fn target_at(
        path: PathBuf,
        kind: LocalFileKind,
        line: u32,
        column: Option<u32>,
    ) -> LocalFileTarget {
        LocalFileTarget {
            path,
            kind,
            location: Some(FileLocation { line, column }),
        }
    }

    #[test]
    fn classifies_directories_including_root_and_dir_symlinks() {
        assert_eq!(
            classify_local_file_url_with_host("file:///", false, "workstation"),
            Some(target(PathBuf::from("/"), LocalFileKind::Directory))
        );

        let dir = tempfile::tempdir().unwrap();
        let subdir = dir.path().join("folder");
        fs::create_dir(&subdir).unwrap();
        fs::set_permissions(&subdir, Permissions::from_mode(0o755)).unwrap();
        let canonical = fs::canonicalize(&subdir).unwrap();
        let link = dir.path().join("folder-link");
        symlink(&subdir, &link).unwrap();

        for path in [&subdir, &link] {
            assert_eq!(
                classify_local_file_url_with_host(&file_url_for(path), false, "workstation"),
                Some(target(canonical.clone(), LocalFileKind::Directory))
            );
        }
    }

    #[test]
    fn classifies_safe_text_media_and_pdf_files() {
        let dir = tempfile::tempdir().unwrap();
        let large_text = vec![b'a'; 8192];
        let files: &[(&str, &[u8], LocalFileKind)] = &[
            ("notes.txt", b"hello world\n", LocalFileKind::SafeText),
            ("empty.txt", b"", LocalFileKind::SafeText),
            ("large.txt", &large_text, LocalFileKind::SafeText),
            ("plain_notes", b"just notes\n", LocalFileKind::SafeText),
            ("README.md", b"# Title\n", LocalFileKind::SafeText),
            (
                "comment.md",
                b"<!-- comment -->\n# Heading\n",
                LocalFileKind::SafeText,
            ),
            (
                "changes.diff",
                b"--- a/foo\n+++ b/foo\n@@ -1 +1 @@\n-a\n+b\n",
                LocalFileKind::SafeText,
            ),
            ("data.json", b"{\"ok\": true}\n", LocalFileKind::SafeText),
            (
                "schema.json",
                b"{\"$schema\": \"https://example.com/schema.json\"}\n",
                LocalFileKind::SafeText,
            ),
            (
                "Cargo.toml",
                b"[package]\nname = \"limux\"\n",
                LocalFileKind::SafeText,
            ),
            ("config.yaml", b"key: value\n", LocalFileKind::SafeText),
            ("settings.yml", b"key: value\n", LocalFileKind::SafeText),
            ("main.rs", b"fn main() {}\n", LocalFileKind::SafeText),
            (
                "lib.rs",
                b"#![allow(dead_code)]\nfn main() {}\n",
                LocalFileKind::SafeText,
            ),
            ("app.dart", b"void main() {}\n", LocalFileKind::SafeText),
            ("doc.pdf", b"%PDF-1.7\n%....\n", LocalFileKind::SafeMedia),
            ("pic.png", SAMPLE_PNG, LocalFileKind::SafeMedia),
            ("movie.mkv", SAMPLE_MKV, LocalFileKind::SafeMedia),
            ("clip.ogg", SAMPLE_OGG, LocalFileKind::SafeMedia),
            ("clip.oga", SAMPLE_OGG, LocalFileKind::SafeMedia),
            ("clip.opus", SAMPLE_OGG, LocalFileKind::SafeMedia),
            ("sound.wav", SAMPLE_WAV, LocalFileKind::SafeMedia),
        ];

        for (name, content, expected_kind) in files {
            let path = dir.path().join(name);
            write_file(&path, content, 0o644);
            let canonical = fs::canonicalize(&path).unwrap();
            assert_eq!(
                classify_local_file_url_with_host(&file_url_for(&path), false, "workstation"),
                Some(target(canonical, *expected_kind)),
                "expected {expected_kind:?} for {name}"
            );
        }

        let safe_target = dir.path().join("notes.txt");
        let link = dir.path().join("notes-link.txt");
        symlink(&safe_target, &link).unwrap();
        assert_eq!(
            classify_local_file_url_with_host(&file_url_for(&link), false, "workstation"),
            Some(target(
                fs::canonicalize(&safe_target).unwrap(),
                LocalFileKind::SafeText
            ))
        );

        let movie = dir.path().join("movie.mkv");
        let extless_link = dir.path().join("latest");
        symlink(&movie, &extless_link).unwrap();
        assert_eq!(
            classify_local_file_url_with_host(&file_url_for(&extless_link), false, "workstation"),
            Some(target(
                fs::canonicalize(&movie).unwrap(),
                LocalFileKind::SafeMedia
            ))
        );
    }

    #[test]
    fn executable_and_special_permission_bits_are_unsafe() {
        let dir = tempfile::tempdir().unwrap();
        for (name, content, mode, expected_kind) in [
            (
                "exec_txt.txt",
                b"hello\n".as_slice(),
                0o755,
                LocalFileKind::UnsafeText,
            ),
            (
                "other_exec.txt",
                b"hello\n".as_slice(),
                0o641,
                LocalFileKind::UnsafeText,
            ),
            (
                "group_exec.png",
                SAMPLE_PNG,
                0o654,
                LocalFileKind::UnsafeFile,
            ),
            (
                "setuid.txt",
                b"hello\n".as_slice(),
                0o4644,
                LocalFileKind::UnsafeText,
            ),
            (
                "setgid.txt",
                b"hello\n".as_slice(),
                0o2644,
                LocalFileKind::UnsafeText,
            ),
        ] {
            let path = dir.path().join(name);
            write_file(&path, content, mode);
            let resolved =
                classify_local_file_url_with_host(&file_url_for(&path), false, "workstation")
                    .unwrap();
            assert_eq!(
                resolved.kind, expected_kind,
                "expected {expected_kind:?} for {name} mode {mode:o}"
            );
        }
    }

    #[test]
    fn unsafe_extensions_dotfiles_and_non_utf8_names_are_unsafe() {
        let dir = tempfile::tempdir().unwrap();
        let cases: &[(&[u8], &[u8], LocalFileKind)] = &[
            (
                b".directory",
                b"[Desktop Entry]\nIcon=folder\n",
                LocalFileKind::UnsafeText,
            ),
            (b".bash", b"echo hi\n", LocalFileKind::UnsafeText),
            (b".desktop", b"plain text\n", LocalFileKind::UnsafeText),
            (
                b"app.desktop",
                b"[Desktop Entry]\nName=Test\nExec=sh\n",
                LocalFileKind::UnsafeText,
            ),
            (
                b"app.kdelnk",
                b"[Desktop Entry]\nName=Test\nExec=sh\n",
                LocalFileKind::UnsafeText,
            ),
            (b"run.sh", b"echo hi\n", LocalFileKind::UnsafeText),
            (b"run.ash", b"echo hi\n", LocalFileKind::UnsafeText),
            (b"script.py", b"print('hi')\n", LocalFileKind::UnsafeText),
            (b"script.js", b"console.log(1)\n", LocalFileKind::UnsafeText),
            (b"script.rb", b"puts 1\n", LocalFileKind::UnsafeText),
            (b"script.pl", b"print 1;\n", LocalFileKind::UnsafeText),
            (b"script.raku", b"say 1;\n", LocalFileKind::UnsafeText),
            (
                b"mix.exs",
                b"defmodule Mix do end\n",
                LocalFileKind::UnsafeText,
            ),
            (b"build.sc", b"println(1)\n", LocalFileKind::UnsafeText),
            (b"page.php", b"<?php echo 1;\n", LocalFileKind::UnsafeText),
            (
                b"index.html",
                b"<!doctype html><script></script>\n",
                LocalFileKind::UnsafeText,
            ),
            (
                b"icon.svg",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>\n",
                LocalFileKind::UnsafeText,
            ),
            (b"doc.xml", b"<root/>\n", LocalFileKind::UnsafeText),
            (b"program.exe", b"MZ\x90\x00", LocalFileKind::UnsafeFile),
            (b"pkg.deb", b"!<arch>\n", LocalFileKind::UnsafeFile),
            (b"app.jar", b"PK\x03\x04\x00\x00", LocalFileKind::UnsafeFile),
            (
                b"demo.service",
                b"[Unit]\nDescription=x\n",
                LocalFileKind::UnsafeText,
            ),
            (
                b"archive.zip",
                b"PK\x03\x04\x00\x00",
                LocalFileKind::UnsafeFile,
            ),
            (
                b"blob.bin",
                b"\x01\x02\x00\x03\x04\xFF",
                LocalFileKind::UnsafeFile,
            ),
            (b"bad\xffname.bash", b"echo hi\n", LocalFileKind::UnsafeText),
            (
                b"bad\xffname.exs",
                b"defmodule M do end\n",
                LocalFileKind::UnsafeText,
            ),
            (
                b"bad\xffname.sc",
                b"println(1)\n",
                LocalFileKind::UnsafeText,
            ),
        ];

        for (name, content, expected_kind) in cases {
            let path = dir.path().join(OsStr::from_bytes(name));
            write_file(&path, content, 0o644);
            let resolved =
                classify_local_file_url_with_host(&file_url_for(&path), false, "workstation")
                    .unwrap();
            assert_eq!(
                resolved.kind,
                *expected_kind,
                "expected {expected_kind:?} for {:?}",
                OsStr::from_bytes(name)
            );
        }
    }

    #[test]
    fn spoofed_content_and_symlinks_are_unsafe() {
        let dir = tempfile::tempdir().unwrap();
        let spoofed: &[(&str, &[u8], LocalFileKind)] = &[
            (
                "shebang.txt",
                b"#!/bin/sh\necho pwn\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "bom-shebang.txt",
                b"\xEF\xBB\xBF#!/usr/bin/env sh\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "desktop.txt",
                b"\n[Desktop Entry]\nExec=id\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "html.txt",
                b"<!doctype html><script>alert(1)</script>",
                LocalFileKind::UnsafeText,
            ),
            (
                "evil.md",
                b"<!DOCTYPE html><script>alert(1)</script>",
                LocalFileKind::UnsafeText,
            ),
            (
                "svg.txt",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "xhtml.txt",
                b"<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Strict//EN\" \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-strict.dtd\"><html xmlns=\"http://www.w3.org/1999/xhtml\"/>\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "polyglot.html",
                b"{\"$schema\": \"x\"}\n<!DOCTYPE html><html><script>alert(1)</script></html>",
                LocalFileKind::UnsafeText,
            ),
            (
                "polyglot.py",
                b"{\"$schema\": \"x\"}\nimport os\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "polyglot.exe",
                b"{\"$schema\": \"x\"}\n",
                LocalFileKind::UnsafeFile,
            ),
            (
                "polyglot.service",
                b"{\"$schema\": \"x\"}\n[Unit]\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "polyglot-ogg.html",
                b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x1e\x01vorbis",
                LocalFileKind::UnsafeFile,
            ),
            (
                "jnlp.txt",
                b"<jnlp spec=\"1.0\"/>",
                LocalFileKind::UnsafeText,
            ),
            (
                "xslt.txt",
                b"<xsl:stylesheet version=\"1.0\" xmlns:xsl=\"http://www.w3.org/1999/XSL/Transform\"/>",
                LocalFileKind::UnsafeText,
            ),
            (
                "bookmarks.txt",
                b"<!DOCTYPE NETSCAPE-Bookmark-file-1>\n<script></script>",
                LocalFileKind::UnsafeText,
            ),
            (
                "flatpakref.txt",
                b"[Flatpak Ref]\nName=x\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "flatpakrepo.txt",
                b"[Flatpak Repo]\nTitle=x\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "powershell.txt",
                b"#Requires -PSEdition Core\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "dbus.txt",
                b"[D-BUS Service]\nName=x\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "unit.txt",
                b"[Unit]\nDescription=x\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "url.txt",
                b"[InternetShortcut]\nURL=x\n",
                LocalFileKind::UnsafeText,
            ),
            (
                "postscript.txt",
                b"%!PS-Adobe-3.0\n",
                LocalFileKind::UnsafeText,
            ),
            ("fake-mkv.png", SAMPLE_MKV, LocalFileKind::UnsafeFile),
            ("fake-ogg.png", SAMPLE_OGG, LocalFileKind::UnsafeFile),
            (
                "elf.png",
                b"\x7fELF\x02\x01\x01\x00",
                LocalFileKind::UnsafeFile,
            ),
            (
                "elf.txt",
                b"\x7fELF\x02\x01\x01\x00",
                LocalFileKind::UnsafeFile,
            ),
            (
                "pe.png",
                b"MZ\x90\x00\x03\x00\x00\x00",
                LocalFileKind::UnsafeFile,
            ),
            (
                "pe.txt",
                b"MZ\x90\x00\x03\x00\x00\x00",
                LocalFileKind::UnsafeFile,
            ),
            (
                "macho.png",
                b"\xCF\xFA\xED\xFE\x07\x00\x00\x01",
                LocalFileKind::UnsafeFile,
            ),
            (
                "macho.txt",
                b"\xCF\xFA\xED\xFE\x07\x00\x00\x01",
                LocalFileKind::UnsafeFile,
            ),
            (
                "class.png",
                b"\xCA\xFE\xBA\xBE\x00\x00\x00\x3D",
                LocalFileKind::UnsafeFile,
            ),
            (
                "class.txt",
                b"\xCA\xFE\xBA\xBE\x00\x00\x00\x3D",
                LocalFileKind::UnsafeFile,
            ),
            ("nul.txt", b"hello\x00world", LocalFileKind::UnsafeFile),
        ];

        for (name, content, expected_kind) in spoofed {
            let path = dir.path().join(name);
            write_file(&path, content, 0o644);
            assert_eq!(
                classify_local_file_url_with_host(&file_url_for(&path), false, "workstation")
                    .unwrap()
                    .kind,
                *expected_kind,
                "expected {expected_kind:?} for spoofed {name}"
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
                LocalFileKind::UnsafeText,
                "expected UnsafeText for symlink {}",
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

        let expected = |path: &Path, kind| Some(target(fs::canonicalize(path).unwrap(), kind));
        let expected_at = |path: &Path, kind, line, col| {
            Some(target_at(fs::canonicalize(path).unwrap(), kind, line, col))
        };

        assert_eq!(
            classify_plain("/", None, None),
            Some(target(PathBuf::from("/"), LocalFileKind::Directory))
        );
        assert_eq!(
            classify_plain(&spaced_notes.to_string_lossy(), None, None),
            expected(&spaced_notes, LocalFileKind::SafeText)
        );
        assert_eq!(
            classify_plain(&spaced.to_string_lossy(), None, None),
            expected(&spaced, LocalFileKind::Directory)
        );
        assert_eq!(
            classify_plain(&link.to_string_lossy(), None, None),
            expected(&cwd_notes, LocalFileKind::SafeText)
        );

        assert_eq!(
            classify_local_link("/", None, false),
            Some(target(PathBuf::from("/"), LocalFileKind::Directory))
        );
        assert_eq!(classify_local_link("/", None, true), None);

        for (raw, expected_target) in [
            ("~", expected(&home, LocalFileKind::Directory)),
            ("~/", expected(&home, LocalFileKind::Directory)),
            (
                "~/notes.txt",
                expected(&home_notes, LocalFileKind::SafeText),
            ),
            (
                "~/notes.txt:42",
                expected_at(&home_notes, LocalFileKind::SafeText, 42, None),
            ),
            ("$HOME", expected(&home, LocalFileKind::Directory)),
            ("$HOME/", expected(&home, LocalFileKind::Directory)),
            (
                "$HOME/notes.txt",
                expected(&home_notes, LocalFileKind::SafeText),
            ),
            (
                "$HOME/notes.txt:42",
                expected_at(&home_notes, LocalFileKind::SafeText, 42, None),
            ),
            (
                "$HOME/notes.txt.   ",
                expected(&home_notes, LocalFileKind::SafeText),
            ),
            ("$PWD", expected(&cwd, LocalFileKind::Directory)),
            ("$PWD/", expected(&cwd, LocalFileKind::Directory)),
            (
                "$PWD/notes.txt",
                expected(&cwd_notes, LocalFileKind::SafeText),
            ),
            (
                "$PWD/notes.txt:42",
                expected_at(&cwd_notes, LocalFileKind::SafeText, 42, None),
            ),
        ] {
            assert_eq!(
                classify_plain(raw, Some(&cwd), Some(&home)),
                expected_target,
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
            ("./notes.txt", notes.as_path(), LocalFileKind::SafeText),
            ("../sibling.txt", sibling.as_path(), LocalFileKind::SafeText),
            (
                ".config/app.toml",
                dot_config.as_path(),
                LocalFileKind::SafeText,
            ),
            ("src/main.rs", src_main.as_path(), LocalFileKind::SafeText),
            ("README.md", readme.as_path(), LocalFileKind::SafeText),
            (
                "./my folder/notes.txt",
                spaced.as_path(),
                LocalFileKind::SafeText,
            ),
            (".", cwd.as_path(), LocalFileKind::Directory),
            ("..", root, LocalFileKind::Directory),
        ] {
            assert_eq!(
                classify_plain(raw, Some(&cwd), None),
                Some(target(
                    fs::canonicalize(expected_path).unwrap(),
                    expected_kind
                )),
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
        fs::create_dir_all(cwd.join("sub")).unwrap();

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
        for (raw, expected, expected_loc) in [
            ("src/main.rs:42", src_main.as_path(), Some((42, None))),
            (
                "src/main.rs:42:10",
                src_main.as_path(),
                Some((42, Some(10))),
            ),
            ("src/main.rs:42:0", src_main.as_path(), Some((42, None))),
            ("README.md:10", readme.as_path(), Some((10, None))),
            ("README.md:42:10", readme.as_path(), Some((42, Some(10)))),
            (
                "README.md:42:10.   ",
                readme.as_path(),
                Some((42, Some(10))),
            ),
            (
                spaced_with_pos.as_str(),
                spaced.as_path(),
                Some((5, Some(3))),
            ),
            ("report:42", report_literal.as_path(), None),
            ("report:10:20", report_plain.as_path(), Some((10, Some(20)))),
            ("other:10:20", other_ten.as_path(), Some((20, None))),
        ] {
            let location = expected_loc.map(|(line, column)| FileLocation { line, column });
            assert_eq!(
                classify_plain(raw, Some(cwd), None),
                Some(LocalFileTarget {
                    path: fs::canonicalize(expected).unwrap(),
                    kind: LocalFileKind::SafeText,
                    location,
                }),
                "failed for {raw}"
            );
        }

        // Directories never keep a line/column location.
        assert_eq!(
            classify_plain("sub:42", Some(cwd), None),
            Some(target(
                fs::canonicalize(cwd.join("sub")).unwrap(),
                LocalFileKind::Directory
            ))
        );

        // Bare `report:0` is blocked as a non-line-col suffix before disk probing;
        // `./report:0` is not stripped and opens only if the literal file exists.
        assert_eq!(classify_plain("report:0", Some(cwd), None), None);
        assert_eq!(classify_plain("./report:0", Some(cwd), None), None);
        assert_eq!(classify_plain(":42", Some(cwd), None), None);
        let report_zero = cwd.join("report:0");
        write_file(&report_zero, b"zero\n", 0o644);
        assert_eq!(
            classify_plain("./report:0", Some(cwd), None),
            Some(target(
                fs::canonicalize(&report_zero).unwrap(),
                LocalFileKind::SafeText
            ))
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

        for (raw, expected, kind, location) in [
            (
                "./notes.txt   ",
                notes.as_path(),
                LocalFileKind::SafeText,
                None,
            ),
            (
                "./notes.txt.   ",
                notes.as_path(),
                LocalFileKind::SafeText,
                None,
            ),
            (
                "src/main.rs:42.   ",
                src_main.as_path(),
                LocalFileKind::SafeText,
                Some(FileLocation {
                    line: 42,
                    column: None,
                }),
            ),
            (
                "src/main.rs,   ",
                src_main.as_path(),
                LocalFileKind::SafeText,
                None,
            ),
            ("spacey ", spacey.as_path(), LocalFileKind::SafeText, None),
            ("dotty.   ", dotty.as_path(), LocalFileKind::SafeText, None),
            (".   ", cwd, LocalFileKind::Directory, None),
            (
                "..   ",
                cwd.parent().unwrap(),
                LocalFileKind::Directory,
                None,
            ),
            ("./.   ", cwd, LocalFileKind::Directory, None),
            ("sub/..   ", cwd, LocalFileKind::Directory, None),
        ] {
            assert_eq!(
                classify_plain(raw, Some(cwd), None),
                Some(LocalFileTarget {
                    path: fs::canonicalize(expected).unwrap(),
                    kind,
                    location,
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

        assert_eq!(
            classify_plain("src/main.rs", Some(&sub), None),
            Some(target(
                fs::canonicalize(&repo_main).unwrap(),
                LocalFileKind::SafeText
            ))
        );
        assert_eq!(
            classify_plain("src/main.rs:42", Some(&sub), None),
            Some(target_at(
                fs::canonicalize(&repo_main).unwrap(),
                LocalFileKind::SafeText,
                42,
                None
            ))
        );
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
            Some(target_at(
                fs::canonicalize(&wt_lib).unwrap(),
                LocalFileKind::SafeText,
                3,
                None
            ))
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
            Some(target(
                fs::canonicalize(&inner_lib).unwrap(),
                LocalFileKind::SafeText
            ))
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

        for (raw, loc) in [
            ("a/src/main.rs", None),
            ("b/src/main.rs", None),
            (
                "a/src/main.rs:12:4",
                Some(FileLocation {
                    line: 12,
                    column: Some(4),
                }),
            ),
        ] {
            assert_eq!(
                classify_plain(raw, Some(&sub), None),
                Some(LocalFileTarget {
                    path: fs::canonicalize(&repo_main).unwrap(),
                    kind: LocalFileKind::SafeText,
                    location: loc,
                }),
                "failed for {raw}"
            );
        }
        assert_eq!(
            classify_plain("a/notes.txt", Some(&sub), None),
            Some(target(
                fs::canonicalize(&real_a_notes).unwrap(),
                LocalFileKind::SafeText
            ))
        );
        assert_eq!(
            classify_plain("b/notes.txt", Some(&sub), None),
            Some(target(
                fs::canonicalize(&sub_notes).unwrap(),
                LocalFileKind::SafeText
            ))
        );

        // When directory `a/` genuinely exists under cwd it opens normally;
        // when it does not exist, `a/` and `b/` must not strip to cwd itself.
        assert_eq!(
            classify_plain("a/", Some(&sub), None),
            Some(target(
                fs::canonicalize(sub.join("a")).unwrap(),
                LocalFileKind::Directory
            ))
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
            Some(target(
                fs::canonicalize(&real_a_notes).unwrap(),
                LocalFileKind::SafeText
            ))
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
            Some(target(
                fs::canonicalize(&plain_notes).unwrap(),
                LocalFileKind::SafeText
            ))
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
                Some(target(
                    fs::canonicalize(&dot_localhost).unwrap(),
                    LocalFileKind::SafeText
                )),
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
            ("./evil.sh:5", LocalFileKind::UnsafeText),
            ("app.desktop:2", LocalFileKind::UnsafeText),
            ("./evil.desktop:10", LocalFileKind::UnsafeText),
            ("exec.txt:3", LocalFileKind::UnsafeText),
            ("./pipe", LocalFileKind::Special),
        ] {
            assert_eq!(
                classify_plain(raw, Some(cwd), None).unwrap().kind,
                expected_kind,
                "unexpected kind for {raw}"
            );
        }

        assert_eq!(
            classify_plain("./evil.sh:5", Some(cwd), None)
                .unwrap()
                .location,
            Some(FileLocation {
                line: 5,
                column: None
            })
        );

        let icon_to_script = cwd.join("icon.png");
        let bin_to_script = cwd.join("foo.bin");
        let script_to_notes = cwd.join("script.sh");
        let empty_exe = cwd.join("empty.exe");
        let shebang_exec_notes = cwd.join("shebang_notes.txt");

        symlink(&script, &icon_to_script).unwrap();
        symlink(&script, &bin_to_script).unwrap();
        symlink(&safe, &script_to_notes).unwrap();
        write_file(&empty_exe, b"", 0o644);
        write_file(&shebang_exec_notes, b"#!/bin/sh\necho hi\n", 0o755);

        for (raw, expected_kind) in [
            ("./icon.png", LocalFileKind::UnsafeFile),
            ("./foo.bin", LocalFileKind::UnsafeFile),
            ("./script.sh", LocalFileKind::UnsafeText),
            ("./empty.exe", LocalFileKind::UnsafeFile),
            ("./shebang_notes.txt", LocalFileKind::UnsafeText),
        ] {
            assert_eq!(
                classify_plain(raw, Some(cwd), None).unwrap().kind,
                expected_kind,
                "unexpected kind for {raw}"
            );
        }
    }

    #[test]
    fn text_header_allows_split_utf8_at_read_limit_and_rejects_binary() {
        let mut split_utf8 = vec![b'a'; HEADER_READ_LIMIT - 1];
        split_utf8.push(0xC3); // first byte of UTF-8 'é'
        assert!(is_text_header(&split_utf8));

        let mut truncated_short = b"abc".to_vec();
        truncated_short.push(0xC3);
        assert!(!is_text_header(&truncated_short));
        assert!(!is_text_header(b"hello\xFFworld"));
        assert!(!is_text_header(b"hello\x07world"));
        assert!(!is_text_header(b"hello\x7Fworld"));
        assert!(is_text_header(b"line1\r\nline2\t\x0Cok"));

        let dir = tempfile::tempdir().unwrap();
        let long_utf8_sh = dir.path().join("long_utf8.sh");
        let mut content = vec![b'a'; HEADER_READ_LIMIT - 1];
        content.extend_from_slice("é tail\n".as_bytes());
        write_file(&long_utf8_sh, &content, 0o644);
        assert_eq!(
            classify_plain(&long_utf8_sh.to_string_lossy(), None, None)
                .unwrap()
                .kind,
            LocalFileKind::UnsafeText
        );

        let bad_utf8_sh = dir.path().join("bad_utf8.sh");
        write_file(&bad_utf8_sh, b"hello\xFFworld\n", 0o644);
        assert_eq!(
            classify_plain(&bad_utf8_sh.to_string_lossy(), None, None)
                .unwrap()
                .kind,
            LocalFileKind::UnsafeFile
        );

        let latin1_txt = dir.path().join("notes-latin1.txt");
        write_file(&latin1_txt, b"caf\xE9\n", 0o644);
        assert_eq!(
            classify_plain(&latin1_txt.to_string_lossy(), None, None)
                .unwrap()
                .kind,
            LocalFileKind::SafeText
        );

        let ansi_log = dir.path().join("build.log");
        write_file(&ansi_log, b"\x1b[32mok\x1b[0m\n", 0o644);
        assert_eq!(
            classify_plain(&ansi_log.to_string_lossy(), None, None)
                .unwrap()
                .kind,
            LocalFileKind::UnsafeFile
        );
    }

    #[test]
    fn resolve_split_cwd_skips_non_utf8_and_relative_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        write_file(&file, b"hello\n", 0o644);

        let mut bad_cwd_bytes = dir.path().as_os_str().as_bytes().to_vec();
        bad_cwd_bytes.extend_from_slice(b"/bad\xFF");
        let bad_cwd = PathBuf::from(OsString::from_vec(bad_cwd_bytes));
        fs::create_dir(&bad_cwd).unwrap();

        assert_eq!(
            resolve_split_cwd(Some(&bad_cwd), &file),
            dir.path().to_str()
        );
        assert_eq!(
            resolve_split_cwd(Some(Path::new(".")), &file),
            dir.path().to_str()
        );
        assert_eq!(
            resolve_split_cwd(Some(dir.path()), &file),
            dir.path().to_str()
        );
    }

    #[test]
    fn plans_local_file_dispatch_safely_for_all_kinds_and_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let utf8_file = dir.path().join("notes.txt");
        write_file(&utf8_file, b"hi\n", 0o644);
        let mut non_utf8_bytes = dir.path().as_os_str().as_bytes().to_vec();
        non_utf8_bytes.extend_from_slice(b"/bad\xFF.sh");
        let non_utf8_file = PathBuf::from(OsString::from_vec(non_utf8_bytes));

        let auto_cfg = FileOpenConfig::default();
        let loc = Some(FileLocation {
            line: 7,
            column: Some(2),
        });
        let mk_target = |path: &Path, kind, location| LocalFileTarget {
            path: path.to_path_buf(),
            kind,
            location,
        };

        // UnsafeText never falls back to LaunchPath.
        let unsafe_utf8 = mk_target(&utf8_file, LocalFileKind::UnsafeText, loc);
        let unsafe_non_utf8 = mk_target(&non_utf8_file, LocalFileKind::UnsafeText, None);
        assert_eq!(
            plan_local_file_dispatch(
                &unsafe_utf8,
                LocalFileAction::Configured,
                None,
                &auto_cfg,
                None
            ),
            LocalFileDispatch::RevealInFolder(utf8_file.clone())
        );
        assert_eq!(
            plan_local_file_dispatch(
                &unsafe_non_utf8,
                LocalFileAction::Configured,
                Some(dir.path()),
                &auto_cfg,
                Some("nvim".into()),
            ),
            LocalFileDispatch::RevealInFolder(non_utf8_file.clone())
        );
        assert_eq!(
            plan_local_file_dispatch(
                &unsafe_utf8,
                LocalFileAction::Configured,
                Some(dir.path()),
                &auto_cfg,
                Some("code".into()),
            ),
            LocalFileDispatch::ExternalEditor {
                command: "code".into(),
                path: utf8_file.clone(),
                location: loc,
                unsafe_text: true,
            }
        );
        assert_eq!(
            plan_local_file_dispatch(
                &unsafe_utf8,
                LocalFileAction::Configured,
                Some(dir.path()),
                &auto_cfg,
                Some("nvim".into()),
            ),
            LocalFileDispatch::TerminalSplit {
                cwd: dir.path().to_str().map(str::to_string),
                command: file_editor::build_terminal_split_command("nvim", &utf8_file, loc)
                    .unwrap(),
            }
        );
        assert_eq!(
            plan_local_file_dispatch(
                &unsafe_utf8,
                LocalFileAction::DefaultApp,
                None,
                &auto_cfg,
                None
            ),
            LocalFileDispatch::RevealInFolder(utf8_file.clone())
        );
        assert_eq!(
            plan_local_file_dispatch(
                &unsafe_utf8,
                LocalFileAction::ShowInFolder,
                None,
                &auto_cfg,
                None
            ),
            LocalFileDispatch::RevealInFolder(utf8_file.clone())
        );

        // SafeText falls back to LaunchPath.
        let safe_utf8 = mk_target(&utf8_file, LocalFileKind::SafeText, loc);
        let safe_non_utf8 = mk_target(&non_utf8_file, LocalFileKind::SafeText, None);
        assert_eq!(
            plan_local_file_dispatch(
                &safe_utf8,
                LocalFileAction::Configured,
                None,
                &auto_cfg,
                None
            ),
            LocalFileDispatch::LaunchPath(utf8_file.clone())
        );
        assert_eq!(
            plan_local_file_dispatch(
                &safe_non_utf8,
                LocalFileAction::Configured,
                Some(dir.path()),
                &auto_cfg,
                Some("nvim".into()),
            ),
            LocalFileDispatch::LaunchPath(non_utf8_file.clone())
        );
        assert_eq!(
            plan_local_file_dispatch(
                &safe_utf8,
                LocalFileAction::Configured,
                Some(dir.path()),
                &auto_cfg,
                Some("code".into()),
            ),
            LocalFileDispatch::ExternalEditor {
                command: "code".into(),
                path: utf8_file.clone(),
                location: loc,
                unsafe_text: false,
            }
        );
        assert_eq!(
            plan_local_file_dispatch(
                &safe_utf8,
                LocalFileAction::DefaultApp,
                None,
                &auto_cfg,
                None
            ),
            LocalFileDispatch::LaunchPath(utf8_file.clone())
        );
        assert_eq!(
            plan_local_file_dispatch(
                &safe_utf8,
                LocalFileAction::ShowInFolder,
                None,
                &auto_cfg,
                None
            ),
            LocalFileDispatch::RevealInFolder(utf8_file.clone())
        );

        // SafeMedia bypasses editor config.
        let media = mk_target(&utf8_file, LocalFileKind::SafeMedia, None);
        assert_eq!(
            plan_local_file_dispatch(
                &media,
                LocalFileAction::Configured,
                None,
                &auto_cfg,
                Some("code".into())
            ),
            LocalFileDispatch::LaunchPath(utf8_file.clone())
        );
        assert_eq!(
            plan_local_file_dispatch(&media, LocalFileAction::ShowInFolder, None, &auto_cfg, None),
            LocalFileDispatch::RevealInFolder(utf8_file.clone())
        );

        // UnsafeFile always reveals in folder.
        let unsafe_file = mk_target(&utf8_file, LocalFileKind::UnsafeFile, None);
        for action in [
            LocalFileAction::Configured,
            LocalFileAction::DefaultApp,
            LocalFileAction::ShowInFolder,
        ] {
            assert_eq!(
                plan_local_file_dispatch(
                    &unsafe_file,
                    action,
                    None,
                    &auto_cfg,
                    Some("code".into())
                ),
                LocalFileDispatch::RevealInFolder(utf8_file.clone())
            );
        }

        // Directory always launches directly.
        let folder = mk_target(dir.path(), LocalFileKind::Directory, None);
        for action in [LocalFileAction::Configured, LocalFileAction::ShowInFolder] {
            assert_eq!(
                plan_local_file_dispatch(&folder, action, None, &auto_cfg, Some("code".into())),
                LocalFileDispatch::LaunchPath(dir.path().to_path_buf())
            );
        }

        // Special launches its parent directory (or Noop for `/`).
        let special = mk_target(&utf8_file, LocalFileKind::Special, None);
        assert_eq!(
            plan_local_file_dispatch(&special, LocalFileAction::Configured, None, &auto_cfg, None),
            LocalFileDispatch::LaunchPath(dir.path().to_path_buf())
        );
        let root_special = mk_target(Path::new("/"), LocalFileKind::Special, None);
        assert_eq!(
            plan_local_file_dispatch(
                &root_special,
                LocalFileAction::Configured,
                None,
                &auto_cfg,
                None
            ),
            LocalFileDispatch::Noop
        );
    }

    #[test]
    fn menu_kind_matches_file_kind_and_editor_availability() {
        let cfg = FileOpenConfig::default();
        let utf8 = PathBuf::from("/tmp/notes.txt");
        let non_utf8 = PathBuf::from(OsString::from_vec(b"/tmp/bad\xFF.sh".to_vec()));
        let mk = |path: &PathBuf, kind| LocalFileTarget {
            path: path.clone(),
            kind,
            location: None,
        };

        for (kind, editor, expected) in [
            (LocalFileKind::Directory, None, LocalFileMenuKind::Directory),
            (
                LocalFileKind::Directory,
                Some("nvim"),
                LocalFileMenuKind::Directory,
            ),
            (
                LocalFileKind::SafeText,
                None,
                LocalFileMenuKind::OpenDefaultOnly,
            ),
            (
                LocalFileKind::SafeText,
                Some("nvim"),
                LocalFileMenuKind::OpenInEditorOrDefault,
            ),
            (
                LocalFileKind::SafeMedia,
                None,
                LocalFileMenuKind::OpenDefaultOnly,
            ),
            (
                LocalFileKind::SafeMedia,
                Some("nvim"),
                LocalFileMenuKind::OpenDefaultOnly,
            ),
            (
                LocalFileKind::UnsafeText,
                None,
                LocalFileMenuKind::ShowInFolderOnly,
            ),
            (
                LocalFileKind::UnsafeText,
                Some("nvim"),
                LocalFileMenuKind::OpenInEditorOnly,
            ),
            (
                LocalFileKind::UnsafeFile,
                None,
                LocalFileMenuKind::ShowInFolderOnly,
            ),
            (
                LocalFileKind::UnsafeFile,
                Some("nvim"),
                LocalFileMenuKind::ShowInFolderOnly,
            ),
            (
                LocalFileKind::Special,
                None,
                LocalFileMenuKind::ShowInFolderOnly,
            ),
            (
                LocalFileKind::Special,
                Some("nvim"),
                LocalFileMenuKind::ShowInFolderOnly,
            ),
        ] {
            let target = mk(&utf8, kind);
            assert_eq!(
                menu_kind_with_editor(&target, &cfg, editor.map(str::to_string)),
                expected,
                "kind={kind:?} editor={editor:?}"
            );
        }

        // Non-UTF-8 paths cannot run in a terminal split, so menu must match fallback.
        assert_eq!(
            menu_kind_with_editor(
                &mk(&non_utf8, LocalFileKind::UnsafeText),
                &cfg,
                Some("nvim".into())
            ),
            LocalFileMenuKind::ShowInFolderOnly
        );
        assert_eq!(
            menu_kind_with_editor(
                &mk(&non_utf8, LocalFileKind::SafeText),
                &cfg,
                Some("nvim".into())
            ),
            LocalFileMenuKind::OpenDefaultOnly
        );
        // External editors preserve raw OsStr bytes, so non-UTF-8 paths remain eligible.
        assert_eq!(
            menu_kind_with_editor(
                &mk(&non_utf8, LocalFileKind::UnsafeText),
                &cfg,
                Some("code".into())
            ),
            LocalFileMenuKind::OpenInEditorOnly
        );
    }
}
