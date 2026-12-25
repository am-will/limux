//! Terminal launch flags, shared by the CLI that forwards them and the GTK
//! host that acts on them so both accept exactly the same command line.
use std::path::PathBuf;

/// A standalone terminal window request (`xdg-terminal-exec`, `-e`, …).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    pub working_directory: Option<PathBuf>,
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub hold: bool,
    pub command: Option<Vec<String>>,
}

impl LaunchOptions {
    /// Any launch flag opens a standalone terminal window, which never
    /// restores or changes `session.json` and never binds the control socket.
    pub fn is_standalone_terminal(&self) -> bool {
        *self != Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedLaunchArgs {
    pub options: LaunchOptions,
    /// Arguments before `-e`/`--` that are not launch flags, in order.
    pub other: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchFlag {
    Command,
    Hold,
    WorkingDirectory,
    AppId,
    Title,
}

/// The flag `arg` names, with the value of a `--flag=value` argument.
fn launch_flag(arg: &str) -> Option<(LaunchFlag, Option<&str>)> {
    match arg {
        "-e" | "--" => return Some((LaunchFlag::Command, None)),
        "--hold" => return Some((LaunchFlag::Hold, None)),
        _ => {}
    }
    let (name, value) = match arg.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (arg, None),
    };
    let flag = match name {
        "--working-directory" | "--dir" => LaunchFlag::WorkingDirectory,
        "--app-id" | "--class" => LaunchFlag::AppId,
        "--title" => LaunchFlag::Title,
        _ => return None,
    };
    Some((flag, value))
}

pub fn is_launch_flag(arg: &str) -> bool {
    launch_flag(arg).is_some()
}

/// Parse launch flags from `args` (without the program name). Everything after
/// `-e` or `--` is the command, verbatim.
pub fn parse_launch_args(args: &[String]) -> Result<ParsedLaunchArgs, String> {
    let mut parsed = ParsedLaunchArgs::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let Some((flag, inline_value)) = launch_flag(arg) else {
            parsed.other.push(arg.clone());
            continue;
        };
        let options = &mut parsed.options;
        match flag {
            LaunchFlag::Command => {
                let command: Vec<String> = rest.cloned().collect();
                if command.first().is_none_or(String::is_empty) {
                    return Err(format!("{arg} requires a command"));
                }
                options.command = Some(command);
                break;
            }
            LaunchFlag::Hold => options.hold = true,
            LaunchFlag::WorkingDirectory | LaunchFlag::AppId | LaunchFlag::Title => {
                let name = arg.split('=').next().unwrap_or(arg);
                let value = inline_value
                    .map(str::to_string)
                    .or_else(|| rest.next().cloned())
                    .ok_or_else(|| format!("{name} requires a value"))?;
                if value.is_empty() && flag != LaunchFlag::Title {
                    return Err(format!("{name} requires a non-empty value"));
                }
                match flag {
                    LaunchFlag::WorkingDirectory => {
                        options.working_directory = Some(PathBuf::from(value));
                    }
                    LaunchFlag::AppId => options.app_id = Some(value),
                    _ => options.title = Some(value),
                }
            }
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<ParsedLaunchArgs, String> {
        parse_launch_args(&strings(args))
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn plain_launch_is_not_standalone_and_returns_other_flags() {
        let parsed = parse(&["--gtk-debug=interactive", "--version"]).unwrap();
        assert!(!parsed.options.is_standalone_terminal());
        assert_eq!(
            parsed.other,
            strings(&["--gtk-debug=interactive", "--version"])
        );
    }

    #[test]
    fn every_launch_flag_opens_a_standalone_terminal() {
        for args in [
            &["--working-directory=/tmp/project"][..],
            &["--dir", "."],
            &["--app-id=org.example.App"],
            &["--title="],
            &["--hold"],
            &["-e", "btop"],
        ] {
            let parsed = parse(args).unwrap();
            assert!(parsed.options.is_standalone_terminal(), "{args:?}");
            assert!(parsed.other.is_empty(), "{args:?}");
            assert!(is_launch_flag(args[0]), "{args:?}");
        }
        for arg in ["--hold=yes", "--directory=/tmp", "-V", "list-workspaces"] {
            assert!(!is_launch_flag(arg), "{arg}");
        }
    }

    #[test]
    fn command_is_verbatim_after_the_launch_flags() {
        let script = "printf '\\033]2;%s\\007' \"$1\"; shift; exec \"$@\"";
        let parsed = parse(&[
            "--working-directory=/home/user/repo",
            "--app-id=org.omarchy.btop",
            "-e",
            "sh",
            "-c",
            script,
            "",
            "--hold",
            "--version",
        ])
        .unwrap();
        assert!(parsed.other.is_empty());
        assert_eq!(
            parsed.options,
            LaunchOptions {
                working_directory: Some(PathBuf::from("/home/user/repo")),
                app_id: Some("org.omarchy.btop".to_string()),
                command: Some(strings(&["sh", "-c", script, "", "--hold", "--version"])),
                ..LaunchOptions::default()
            }
        );
    }

    #[test]
    fn aliases_separate_values_and_double_dash_work() {
        let parsed = parse(&[
            "--dir",
            "/var/tmp",
            "--class",
            "TUI.float",
            "--title",
            "-v",
            "--hold",
            "--",
            "htop",
        ])
        .unwrap();
        assert!(parsed.other.is_empty(), "a title is never a flag");
        assert_eq!(
            parsed.options,
            LaunchOptions {
                working_directory: Some(PathBuf::from("/var/tmp")),
                app_id: Some("TUI.float".to_string()),
                title: Some("-v".to_string()),
                hold: true,
                command: Some(strings(&["htop"])),
            }
        );
    }

    #[test]
    fn rejects_missing_and_empty_values() {
        for args in [
            &["-e"][..],
            &["--"],
            &["-e", ""],
            &["--working-directory"],
            &["--working-directory="],
            &["--dir", ""],
            &["--app-id"],
            &["--app-id="],
            &["--title"],
        ] {
            assert!(parse(args).is_err(), "expected an error for {args:?}");
        }
    }
}
