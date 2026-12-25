use std::env;
use std::ffi::{OsStr, OsString};
use std::mem;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use gtk::glib;
use gtk4 as gtk;

use crate::app_config::{EditorLaunchMode, FileOpenConfig, FileOpenHandler};
use crate::local_file_link::FileLocation;
use crate::pane;
use crate::terminal;

const IMMEDIATE_FAILURE_WINDOW: Duration = Duration::from_secs(2);
const ENV_EDITOR_VARS: &[&str] = &["VISUAL", "EDITOR", "PAGER"];

const TERMINAL_EDITORS_AND_PAGERS: &[&str] = &[
    "amp", "bat", "batcat", "ed", "ex", "helix", "hx", "jed", "joe", "kak", "kakoune", "less",
    "mg", "micro", "moar", "moor", "more", "most", "nano", "ne", "nvim", "nvimdiff", "ov", "pg",
    "rview", "rvim", "vi", "view", "vim", "vimdiff", "vis",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorLaunchKind {
    External,
    TerminalSplit,
}

pub fn resolve_editor_command(config: &FileOpenConfig) -> Option<String> {
    resolve_editor_command_with_env(config, |name| env::var(name).ok())
}

fn sanitize_command(raw: &str) -> Option<String> {
    if raw.bytes().any(|b| matches!(b, b'\0' | b'\n' | b'\r')) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("direct:") || trimmed.starts_with("shell:") {
        return None;
    }
    Some(trimmed.to_string())
}

fn resolve_editor_command_with_env(
    config: &FileOpenConfig,
    get_env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    match config.handler {
        FileOpenHandler::SystemDefault => None,
        FileOpenHandler::CustomCommand => sanitize_command(&config.command),
        FileOpenHandler::Environment => ENV_EDITOR_VARS
            .iter()
            .find_map(|&name| get_env(name).and_then(|value| sanitize_command(&value))),
    }
}

fn basename_lower(token: &str) -> String {
    Path::new(token)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(token)
        .to_ascii_lowercase()
}

fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut in_word = false;

    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if escaped {
            current.push(ch);
            escaped = false;
            in_word = true;
            continue;
        }
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            current.push(chars.next().unwrap());
                            continue;
                        }
                    }
                    current.push('\\');
                }
                _ => current.push(ch),
            },
            None => match ch {
                '\\' => escaped = true,
                '\'' | '"' => {
                    quote = Some(ch);
                    in_word = true;
                }
                c if c.is_ascii_whitespace() => {
                    if in_word {
                        words.push(mem::take(&mut current));
                        in_word = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_word = true;
                }
            },
            Some(_) => unreachable!(),
        }
    }
    if escaped {
        current.push('\\');
        in_word = true;
    }
    if in_word {
        words.push(current);
    }
    words
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.bytes();
    matches!(chars.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && chars.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn command_executable_and_args(command: &str) -> Option<(String, Vec<String>)> {
    let mut tokens = shell_words(command);
    let mut index = 0;

    while index < tokens.len() {
        let base = basename_lower(&tokens[index]);

        if base == "env" {
            index += 1;
            while index < tokens.len() {
                let value = tokens[index].as_str();
                if value == "--" {
                    index += 1;
                    break;
                }
                if value == "-S" || value == "--split-string" {
                    if index + 1 < tokens.len() {
                        let payload = shell_words(&tokens[index + 1]);
                        tokens.splice(index + 1..=index + 1, payload);
                    }
                    index += 1;
                    continue;
                }
                if let Some(payload) = value.strip_prefix("--split-string=") {
                    let split = shell_words(payload);
                    tokens.splice(index..=index, split);
                    continue;
                }
                if matches!(value, "-u" | "--unset" | "-C" | "--chdir") {
                    index += 2;
                    continue;
                }
                if is_env_assignment(value) || value.starts_with('-') {
                    index += 1;
                    continue;
                }
                break;
            }
            continue;
        }

        if matches!(base.as_str(), "exec" | "command" | "nice" | "sudo") {
            index += 1;
            while index < tokens.len() && tokens[index].starts_with('-') {
                let opt = tokens[index].as_str();
                index += 1;
                if opt == "--" {
                    break;
                }
                let takes_value = match base.as_str() {
                    "exec" => opt == "-a",
                    "nice" => matches!(opt, "-n" | "--adjustment"),
                    "sudo" => matches!(
                        opt,
                        "-u" | "--user"
                            | "-g"
                            | "--group"
                            | "-C"
                            | "--close-from"
                            | "-D"
                            | "--chdir"
                            | "-p"
                            | "--prompt"
                            | "-h"
                            | "--host"
                            | "-U"
                            | "--other-user"
                            | "-r"
                            | "--role"
                            | "-t"
                            | "--type"
                    ),
                    _ => false,
                };
                if takes_value && index < tokens.len() {
                    index += 1;
                }
            }
            continue;
        }

        if is_env_assignment(&tokens[index]) {
            index += 1;
            continue;
        }
        break;
    }

    let executable = tokens.get(index)?;
    let name = basename_lower(executable);
    let args = tokens[index + 1..].to_vec();
    Some((name, args))
}

pub fn resolve_launch_kind(command: &str, mode: EditorLaunchMode) -> EditorLaunchKind {
    match mode {
        EditorLaunchMode::External => EditorLaunchKind::External,
        EditorLaunchMode::TerminalSplit => EditorLaunchKind::TerminalSplit,
        EditorLaunchMode::Auto => {
            if is_terminal_command(command) {
                EditorLaunchKind::TerminalSplit
            } else {
                EditorLaunchKind::External
            }
        }
    }
}

fn is_terminal_command(command: &str) -> bool {
    let Some((name, args)) = command_executable_and_args(command) else {
        return false;
    };
    if TERMINAL_EDITORS_AND_PAGERS.contains(&name.as_str()) {
        return true;
    }
    let opts = match args.iter().position(|arg| arg == "--") {
        Some(i) => &args[..i],
        None => args.as_slice(),
    };
    match name.as_str() {
        "emacs" => opts
            .iter()
            .any(|arg| matches!(arg.as_str(), "-nw" | "--no-window-system")),
        "emacsclient" => opts
            .iter()
            .any(|arg| matches!(arg.as_str(), "-t" | "-nw" | "--tty")),
        _ => false,
    }
}

fn path_with_location(path: &Path, location: Option<FileLocation>) -> OsString {
    let mut out = OsString::from(path.as_os_str());
    if let Some(loc) = location {
        out.push(format!(":{}", loc.line));
        if let Some(col) = loc.column {
            out.push(format!(":{col}"));
        }
    }
    out
}

fn plus_line_col_arg(loc: FileLocation) -> OsString {
    match loc.column {
        Some(col) => OsString::from(format!("+{}:{col}", loc.line)),
        None => OsString::from(format!("+{}", loc.line)),
    }
}

fn editor_arguments(command: &str, path: &Path, location: Option<FileLocation>) -> Vec<OsString> {
    let Some((name, args)) = command_executable_and_args(command) else {
        return vec![OsString::from(path.as_os_str())];
    };
    let path_arg = OsString::from(path.as_os_str());

    if let Some(eoo_idx) = args.iter().position(|arg| arg == "--") {
        let before_eoo = &args[..eoo_idx];
        return match name.as_str() {
            "code" | "code-insiders" | "codium" | "vscodium" | "cursor" | "windsurf"
            | "antigravity" | "positron"
                if before_eoo
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "-g" | "--goto")) =>
            {
                vec![path_with_location(path, location)]
            }
            "zed" | "zeditor" | "subl" | "sublime_text" | "hx" | "helix" | "micro" | "lapce"
            | "fleet" | "lite-xl" => {
                vec![path_with_location(path, location)]
            }
            _ => vec![path_arg],
        };
    }

    match name.as_str() {
        "code" | "code-insiders" | "codium" | "vscodium" | "cursor" | "windsurf"
        | "antigravity" | "positron" => {
            if let Some(loc) = location {
                let mut out = Vec::with_capacity(2);
                if !args
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "-g" | "--goto"))
                {
                    out.push(OsString::from("--goto"));
                }
                out.push(path_with_location(path, Some(loc)));
                out
            } else {
                vec![path_arg]
            }
        }
        "zed" | "zeditor" | "subl" | "sublime_text" | "hx" | "helix" | "micro" | "lapce"
        | "fleet" | "lite-xl" => {
            vec![path_with_location(path, location)]
        }
        "vim" | "nvim" | "gvim" | "mvim" | "view" | "rview" | "rvim" => {
            let mut out = Vec::with_capacity(3);
            if let Some(loc) = location {
                let expr = match loc.column {
                    Some(col) => format!("+call cursor({},{col})", loc.line),
                    None => format!("+{}", loc.line),
                };
                out.push(OsString::from(expr));
            }
            out.push(OsString::from("--"));
            out.push(path_arg);
            out
        }
        "nano" => {
            let mut out = Vec::with_capacity(3);
            if let Some(loc) = location {
                let expr = match loc.column {
                    Some(col) => format!("+{},{col}", loc.line),
                    None => format!("+{}", loc.line),
                };
                out.push(OsString::from(expr));
            }
            out.push(OsString::from("--"));
            out.push(path_arg);
            out
        }
        "emacs" | "emacsclient" | "kak" | "kakoune" | "gedit" | "gnome-text-editor" | "pluma"
        | "xed" => {
            let mut out = Vec::with_capacity(2);
            if let Some(loc) = location {
                out.push(plus_line_col_arg(loc));
            }
            out.push(path_arg);
            out
        }
        "kate" | "kwrite" | "goland" | "rustrover" | "idea" | "pycharm" | "webstorm" | "clion"
        | "rubymine" | "phpstorm" | "rider" | "datagrip" | "studio" => {
            let mut out = Vec::with_capacity(5);
            if let Some(loc) = location {
                out.push(OsString::from("--line"));
                out.push(OsString::from(loc.line.to_string()));
                if let Some(col) = loc.column {
                    out.push(OsString::from("--column"));
                    out.push(OsString::from(col.to_string()));
                }
            }
            out.push(path_arg);
            out
        }
        "vi" | "less" | "more" | "most" | "joe" | "jed" | "mg" | "ne" | "ov" | "moar" | "moor"
        | "geany" => {
            let mut out = Vec::with_capacity(2);
            if let Some(loc) = location {
                out.push(OsString::from(format!("+{}", loc.line)));
            }
            out.push(path_arg);
            out
        }
        "bat" | "batcat" => {
            let mut out = Vec::with_capacity(5);
            if !args
                .iter()
                .any(|arg| arg == "--paging" || arg.starts_with("--paging="))
            {
                out.push(OsString::from("--paging=always"));
            }
            if let Some(loc) = location {
                out.push(OsString::from("--highlight-line"));
                out.push(OsString::from(loc.line.to_string()));
            }
            out.push(OsString::from("--"));
            out.push(path_arg);
            out
        }
        _ => vec![path_arg],
    }
}

pub fn build_terminal_split_command(
    command: &str,
    path: &Path,
    location: Option<FileLocation>,
) -> Option<String> {
    let command = sanitize_command(command)?;
    let args = editor_arguments(&command, path, location);
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(command);
    for arg in &args {
        let text = arg.to_str()?;
        parts.push(pane::shell_quote(text));
    }
    Some(parts.join(" "))
}

fn build_external_command(
    command: &str,
    args: &[OsString],
    working_dir: &Path,
    in_flatpak: bool,
) -> Command {
    let script = format!("{command} \"$@\"");
    let mut cmd = if in_flatpak {
        let mut cmd = Command::new("/app/bin/host-spawn");
        cmd.args(["--no-pty", "--cwd"])
            .arg(working_dir.as_os_str())
            .args(["/bin/sh", "-c", &script, "_"]);
        cmd
    } else {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script, "_"]).current_dir(working_dir);
        cmd
    };
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn resolve_external_working_dir<'a>(cwd: Option<&'a Path>, path: &'a Path) -> &'a Path {
    cwd.filter(|dir| dir.is_absolute() && dir.is_dir())
        .or_else(|| {
            path.parent()
                .filter(|dir| dir.is_absolute() && dir.is_dir())
        })
        .unwrap_or_else(|| Path::new("/"))
}

pub fn spawn_external_editor(
    command: &str,
    path: &Path,
    location: Option<FileLocation>,
    cwd: Option<&Path>,
    on_immediate_failure: impl FnOnce() + 'static,
) {
    let args = editor_arguments(command, path, location);
    let working_dir = resolve_external_working_dir(cwd, path);

    let mut cmd = build_external_command(command, &args, working_dir, terminal::in_flatpak());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            eprintln!("limux: failed to spawn editor command `{command}`: {err}");
            on_immediate_failure();
            return;
        }
    };

    let started = Instant::now();
    let command_label = command.to_string();
    let mut on_immediate_failure = Some(on_immediate_failure);
    let pid = glib::Pid(child.id() as i32);
    glib::child_watch_add_local(pid, move |_, wait_status| {
        let status = ExitStatus::from_raw(wait_status);
        if !status.success() && started.elapsed() <= IMMEDIATE_FAILURE_WINDOW {
            eprintln!("limux: editor command `{command_label}` exited early with {status}");
            if let Some(callback) = on_immediate_failure.take() {
                callback();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::ffi::OsStringExt;

    fn loc(line: u32, column: Option<u32>) -> Option<FileLocation> {
        Some(FileLocation { line, column })
    }

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn resolves_editor_command_from_config_and_env_priority() {
        let sys = FileOpenConfig::default();
        assert_eq!(
            resolve_editor_command_with_env(&sys, |_| Some("nvim".into())),
            None
        );

        let custom = FileOpenConfig {
            handler: FileOpenHandler::CustomCommand,
            command: "  code --reuse-window  ".into(),
            launch_mode: EditorLaunchMode::Auto,
        };
        assert_eq!(
            resolve_editor_command_with_env(&custom, |_| None),
            Some("code --reuse-window".into())
        );
        for bad in [
            "",
            "   ",
            "vim\nrm -rf /",
            "vim\r",
            "vim\0",
            "direct:nvim",
            "shell:nvim",
            "  direct:code  ",
            "  shell:vim  ",
        ] {
            let cfg = FileOpenConfig {
                handler: FileOpenHandler::CustomCommand,
                command: bad.into(),
                launch_mode: EditorLaunchMode::Auto,
            };
            assert_eq!(resolve_editor_command_with_env(&cfg, |_| None), None);
        }

        let env_cfg = FileOpenConfig {
            handler: FileOpenHandler::Environment,
            command: "ignored".into(),
            launch_mode: EditorLaunchMode::Auto,
        };
        assert_eq!(
            resolve_editor_command_with_env(&env_cfg, |k| match k {
                "VISUAL" => Some("  ".into()),
                "EDITOR" => Some("nvim\n".into()),
                "PAGER" => Some("less -R".into()),
                _ => None,
            }),
            Some("less -R".into())
        );
        assert_eq!(
            resolve_editor_command_with_env(&env_cfg, |k| match k {
                "VISUAL" => Some("code".into()),
                "EDITOR" => Some("nvim".into()),
                _ => None,
            }),
            Some("code".into())
        );
    }

    #[test]
    fn tokenizes_shell_words_and_detects_terminal_commands() {
        assert_eq!(
            shell_words(r#"env FOO="a b\"c" 'd e' f\ g"#),
            vec!["env", r#"FOO=a b"c"#, "d e", "f g"]
        );
        assert_eq!(shell_words("foo 'bar baz"), vec!["foo", "bar baz"]);
        assert_eq!(shell_words(r"foo\"), vec![r"foo\"]);

        assert_eq!(
            command_executable_and_args("./my=editor"),
            Some(("my=editor".into(), vec![]))
        );
        assert_eq!(
            command_executable_and_args("bin/nvim=1"),
            Some(("nvim=1".into(), vec![]))
        );

        for terminal_cmd in [
            "vi",
            "vim",
            "/usr/bin/nvim -u NONE",
            "nano",
            "hx",
            "helix",
            "kak",
            "less -R",
            "more",
            "most",
            "bat",
            "batcat --style=plain",
            "micro",
            "env FOO=1 nvim",
            "env -u TERM -C /tmp nvim",
            r#"env -S "vim -u NONE""#,
            "env --split-string='less -R'",
            "sudo -u root nano",
            "sudo -U root nano",
            "sudo -D /tmp vim",
            "sudo -h box less",
            "nice -n 5 vim",
            "nice --adjustment 5 vim",
            "command -p less",
            "exec -a myvim vim",
            "FOO=bar hx",
            "emacs -nw",
            "emacs --no-window-system",
            "emacsclient -t",
            "emacsclient -nw",
            "emacsclient --tty",
        ] {
            assert!(
                is_terminal_command(terminal_cmd),
                "expected terminal command: {terminal_cmd}"
            );
            assert_eq!(
                resolve_launch_kind(terminal_cmd, EditorLaunchMode::Auto),
                EditorLaunchKind::TerminalSplit
            );
            assert_eq!(
                resolve_launch_kind(terminal_cmd, EditorLaunchMode::External),
                EditorLaunchKind::External
            );
        }

        for gui_cmd in [
            "code",
            "code --reuse-window",
            "zed",
            "subl",
            "kate",
            "emacs",
            "emacs -- -nw",
            "emacsclient -c",
            "my-wrapper",
        ] {
            assert!(
                !is_terminal_command(gui_cmd),
                "expected external command: {gui_cmd}"
            );
            assert_eq!(
                resolve_launch_kind(gui_cmd, EditorLaunchMode::Auto),
                EditorLaunchKind::External
            );
            assert_eq!(
                resolve_launch_kind(gui_cmd, EditorLaunchMode::TerminalSplit),
                EditorLaunchKind::TerminalSplit
            );
        }
    }

    #[test]
    fn formats_editor_arguments_for_each_family_and_preserves_non_utf8_paths() {
        let p = Path::new("/tmp/my file.rs");
        assert_eq!(
            editor_arguments("code", p, loc(42, Some(7))),
            os_args(&["--goto", "/tmp/my file.rs:42:7"])
        );
        assert_eq!(
            editor_arguments("code --goto", p, loc(42, None)),
            os_args(&["/tmp/my file.rs:42"])
        );
        assert_eq!(
            editor_arguments("code --", p, loc(10, Some(3))),
            os_args(&["/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("code -- --goto", p, loc(10, Some(3))),
            os_args(&["/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("code --goto --", p, loc(10, Some(3))),
            os_args(&["/tmp/my file.rs:10:3"])
        );
        assert_eq!(
            editor_arguments("code", p, None),
            os_args(&["/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("zed", p, loc(10, Some(3))),
            os_args(&["/tmp/my file.rs:10:3"])
        );
        assert_eq!(
            editor_arguments("zed --", p, loc(10, Some(3))),
            os_args(&["/tmp/my file.rs:10:3"])
        );
        assert_eq!(
            editor_arguments("nvim", p, loc(10, Some(3))),
            os_args(&["+call cursor(10,3)", "--", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("nvim --", p, loc(10, Some(3))),
            os_args(&["/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("vim", p, loc(10, None)),
            os_args(&["+10", "--", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("nano", p, loc(10, Some(3))),
            os_args(&["+10,3", "--", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("nano", p, None),
            os_args(&["--", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("emacs -nw", p, loc(10, Some(3))),
            os_args(&["+10:3", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("kate", p, loc(10, Some(3))),
            os_args(&["--line", "10", "--column", "3", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("kate", p, loc(10, None)),
            os_args(&["--line", "10", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("idea", p, loc(10, Some(3))),
            os_args(&["--line", "10", "--column", "3", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("rustrover", p, loc(10, None)),
            os_args(&["--line", "10", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("idea --", p, loc(10, Some(3))),
            os_args(&["/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("less", p, loc(10, Some(3))),
            os_args(&["+10", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("bat", p, loc(10, Some(3))),
            os_args(&[
                "--paging=always",
                "--highlight-line",
                "10",
                "--",
                "/tmp/my file.rs"
            ])
        );
        assert_eq!(
            editor_arguments("bat --", p, loc(10, Some(3))),
            os_args(&["/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("bat --paging=never", p, None),
            os_args(&["--", "/tmp/my file.rs"])
        );
        assert_eq!(
            editor_arguments("custom-viewer", p, loc(10, Some(3))),
            os_args(&["/tmp/my file.rs"])
        );

        let non_utf8 = OsString::from_vec(b"/tmp/bad\xFF.rs".to_vec());
        let non_utf8_path = Path::new(&non_utf8);
        let mut expected_loc = non_utf8.clone();
        expected_loc.push(":5:2");
        assert_eq!(
            editor_arguments("code", non_utf8_path, loc(5, Some(2))),
            vec![OsString::from("--goto"), expected_loc]
        );
    }

    #[test]
    fn builds_quoted_terminal_split_command_and_rejects_non_utf8_paths() {
        let tricky = Path::new("/tmp/$(id)`whoami` 'a b'.txt");
        let cmd = build_terminal_split_command("nvim", tricky, loc(7, Some(2))).unwrap();
        assert_eq!(
            cmd,
            "nvim '+call cursor(7,2)' -- '/tmp/$(id)`whoami` '\\''a b'\\''.txt'"
        );

        let non_utf8 = OsString::from_vec(b"/tmp/bad\xFF.txt".to_vec());
        assert_eq!(
            build_terminal_split_command("nvim", Path::new(&non_utf8), None),
            None
        );

        for bad in ["", "direct:nvim", "shell:nvim", "nvim\nrm -rf /"] {
            assert_eq!(build_terminal_split_command(bad, tricky, None), None);
        }
    }

    #[test]
    fn builds_native_and_flatpak_external_commands_without_interpolating_paths() {
        let path = Path::new("/tmp/$(id)/notes.txt");
        let args = editor_arguments("code", path, loc(12, Some(4)));
        let cwd = Path::new("/work");

        let native = build_external_command("code --wait", &args, cwd, false);
        assert_eq!(native.get_program(), "/bin/sh");
        assert_eq!(native.get_current_dir(), Some(cwd));
        let native_args: Vec<_> = native.get_args().collect();
        assert_eq!(
            native_args,
            vec![
                OsStr::new("-c"),
                OsStr::new("code --wait \"$@\""),
                OsStr::new("_"),
                OsStr::new("--goto"),
                OsStr::new("/tmp/$(id)/notes.txt:12:4"),
            ]
        );

        let flatpak = build_external_command("code --wait", &args, cwd, true);
        assert_eq!(flatpak.get_program(), "/app/bin/host-spawn");
        let flatpak_args: Vec<_> = flatpak.get_args().collect();
        assert_eq!(
            flatpak_args,
            vec![
                OsStr::new("--no-pty"),
                OsStr::new("--cwd"),
                OsStr::new("/work"),
                OsStr::new("/bin/sh"),
                OsStr::new("-c"),
                OsStr::new("code --wait \"$@\""),
                OsStr::new("_"),
                OsStr::new("--goto"),
                OsStr::new("/tmp/$(id)/notes.txt:12:4"),
            ]
        );

        let non_utf8_dir = OsString::from_vec(b"/tmp/dir\xFF".to_vec());
        let non_utf8_path = OsString::from_vec(b"/tmp/dir\xFF/file\xFE.rs".to_vec());
        let non_utf8_args = editor_arguments("custom-viewer", Path::new(&non_utf8_path), None);
        let native_raw = build_external_command(
            "custom-viewer",
            &non_utf8_args,
            Path::new(&non_utf8_dir),
            false,
        );
        assert_eq!(native_raw.get_current_dir(), Some(Path::new(&non_utf8_dir)));
        assert_eq!(
            native_raw.get_args().last(),
            Some(non_utf8_path.as_os_str())
        );

        let flatpak_raw = build_external_command(
            "custom-viewer",
            &non_utf8_args,
            Path::new(&non_utf8_dir),
            true,
        );
        let flatpak_raw_args: Vec<_> = flatpak_raw.get_args().collect();
        assert_eq!(flatpak_raw_args[1], OsStr::new("--cwd"));
        assert_eq!(flatpak_raw_args[2], non_utf8_dir.as_os_str());
        assert_eq!(flatpak_raw_args.last(), Some(&non_utf8_path.as_os_str()));
    }

    #[test]
    fn resolve_external_working_dir_requires_absolute_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        fs::write(&file, b"hi").unwrap();

        assert_eq!(
            resolve_external_working_dir(Some(Path::new(".")), &file),
            dir.path()
        );
        assert_eq!(
            resolve_external_working_dir(Some(Path::new("relative")), Path::new("file.txt")),
            Path::new("/")
        );
        assert_eq!(
            resolve_external_working_dir(Some(dir.path()), &file),
            dir.path()
        );
    }
}
