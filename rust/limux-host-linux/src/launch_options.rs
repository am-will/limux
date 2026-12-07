use std::path::PathBuf;

/// Command-line launch options parsed by the GTK host before handing
/// remaining GTK/GApplication flags to `adw::Application::run_with_args`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LaunchOptions {
    pub working_directory: Option<PathBuf>,
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub hold: bool,
    pub command: Option<Vec<String>>,
}

/// Result of parsing `argv` for the GTK host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedHostArgs {
    pub show_version: bool,
    pub launch: LaunchOptions,
    /// Arguments to pass to `adw::Application::run_with_args` (always begins
    /// with `argv[0]`).
    pub gtk_args: Vec<String>,
}

impl LaunchOptions {
    /// Returns true when the host should open a minimal standalone terminal
    /// window without restoring or overwriting `session.json` or binding the
    /// primary control socket.
    pub(crate) fn is_standalone_terminal(&self) -> bool {
        self.command.is_some() || self.app_id.is_some() || self.title.is_some() || self.hold
    }

    /// Resolves the GTK/Wayland application ID to register on `adw::Application`.
    /// Falls back to `default_app_id` if `--app-id` is invalid for GApplication,
    /// returning a warning message for stderr.
    pub(crate) fn resolve_application_id<'a>(
        &'a self,
        default_app_id: &'a str,
        is_valid: impl FnOnce(&str) -> bool,
    ) -> (&'a str, Option<String>) {
        let Some(requested) = self.app_id.as_deref() else {
            return (default_app_id, None);
        };
        if is_valid(requested) {
            (requested, None)
        } else {
            (
                default_app_id,
                Some(format!(
                    "ignoring invalid --app-id '{requested}' (must be a valid D-Bus application ID with at least two dot-separated segments); using '{default_app_id}'"
                )),
            )
        }
    }
}

pub(crate) fn parse_host_args<I, S>(args: I) -> Result<ParsedHostArgs, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = args.into_iter().map(Into::into).collect();
    let argv0 = raw
        .first()
        .cloned()
        .unwrap_or_else(|| "limux-host".to_string());

    let mut show_version = false;
    let mut launch = LaunchOptions::default();
    let mut gtk_args = vec![argv0];

    let mut idx = 1usize;
    while idx < raw.len() {
        let arg = raw[idx].as_str();
        match arg {
            "-e" | "--" => {
                let cmd = raw[idx + 1..].to_vec();
                if cmd.is_empty() {
                    return Err(format!("{arg} requires a command"));
                }
                launch.command = Some(cmd);
                break;
            }
            "--version" | "-v" => {
                show_version = true;
                idx += 1;
            }
            "--hold" => {
                launch.hold = true;
                idx += 1;
            }
            "--working-directory" | "--dir" => {
                let value = raw
                    .get(idx + 1)
                    .ok_or_else(|| format!("{arg} requires a path"))?;
                if value.is_empty() {
                    return Err(format!("{arg} requires a non-empty path"));
                }
                launch.working_directory = Some(PathBuf::from(value));
                idx += 2;
            }
            "--app-id" | "--class" => {
                let value = raw
                    .get(idx + 1)
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                if value.is_empty() {
                    return Err(format!("{arg} requires a non-empty value"));
                }
                launch.app_id = Some(value.clone());
                idx += 2;
            }
            "--title" => {
                let value = raw
                    .get(idx + 1)
                    .ok_or_else(|| "--title requires a value".to_string())?;
                launch.title = Some(value.clone());
                idx += 2;
            }
            _ => {
                if let Some(value) = arg
                    .strip_prefix("--working-directory=")
                    .or_else(|| arg.strip_prefix("--dir="))
                {
                    if value.is_empty() {
                        return Err("--working-directory requires a non-empty path".to_string());
                    }
                    launch.working_directory = Some(PathBuf::from(value));
                    idx += 1;
                } else if let Some(value) = arg
                    .strip_prefix("--app-id=")
                    .or_else(|| arg.strip_prefix("--class="))
                {
                    if value.is_empty() {
                        return Err("--app-id requires a non-empty value".to_string());
                    }
                    launch.app_id = Some(value.to_string());
                    idx += 1;
                } else if let Some(value) = arg.strip_prefix("--title=") {
                    launch.title = Some(value.to_string());
                    idx += 1;
                } else {
                    gtk_args.push(raw[idx].clone());
                    idx += 1;
                }
            }
        }
    }

    Ok(ParsedHostArgs {
        show_version,
        launch,
        gtk_args,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_launch_is_not_standalone_and_preserves_gtk_flags() {
        let parsed = parse_host_args(["limux-host", "--gtk-debug=interactive"]).unwrap();
        assert!(!parsed.show_version);
        assert!(!parsed.launch.is_standalone_terminal());
        assert_eq!(parsed.launch, LaunchOptions::default());
        assert_eq!(
            parsed.gtk_args,
            vec!["limux-host", "--gtk-debug=interactive"]
        );
    }

    #[test]
    fn working_directory_alone_keeps_workspace_mode() {
        let parsed = parse_host_args(["limux-host", "--working-directory=/tmp/project"]).unwrap();
        assert!(!parsed.launch.is_standalone_terminal());
        assert_eq!(
            parsed.launch.working_directory,
            Some(PathBuf::from("/tmp/project"))
        );
        assert_eq!(parsed.gtk_args, vec!["limux-host"]);
    }

    #[test]
    fn omarchy_tui_launch_parses_app_id_dir_and_exec_verbatim() {
        let parsed = parse_host_args([
            "limux-host",
            "--working-directory=/home/user/repo",
            "--app-id=org.omarchy.btop",
            "-e",
            "sh",
            "-c",
            "printf '\\033]2;%s\\007' \"$1\"; shift; exec \"$@\"",
            "_",
            "btop",
            "btop",
            "-v",
            "--version",
        ])
        .unwrap();

        assert!(!parsed.show_version);
        assert!(parsed.launch.is_standalone_terminal());
        assert_eq!(
            parsed.launch.working_directory,
            Some(PathBuf::from("/home/user/repo"))
        );
        assert_eq!(parsed.launch.app_id.as_deref(), Some("org.omarchy.btop"));
        assert_eq!(parsed.launch.title, None);
        assert!(!parsed.launch.hold);
        assert_eq!(
            parsed.launch.command,
            Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                "printf '\\033]2;%s\\007' \"$1\"; shift; exec \"$@\"".to_string(),
                "_".to_string(),
                "btop".to_string(),
                "btop".to_string(),
                "-v".to_string(),
                "--version".to_string(),
            ])
        );
        assert_eq!(parsed.gtk_args, vec!["limux-host"]);
    }

    #[test]
    fn aliases_title_hold_and_double_dash_work() {
        let parsed = parse_host_args([
            "limux-host",
            "--dir",
            "/var/tmp",
            "--class",
            "TUI.float",
            "--title",
            "-v",
            "--hold",
            "--",
            "htop",
            "--version",
        ])
        .unwrap();

        assert!(!parsed.show_version);
        assert!(parsed.launch.is_standalone_terminal());
        assert_eq!(
            parsed.launch.working_directory,
            Some(PathBuf::from("/var/tmp"))
        );
        assert_eq!(parsed.launch.app_id.as_deref(), Some("TUI.float"));
        assert_eq!(parsed.launch.title.as_deref(), Some("-v"));
        assert!(parsed.launch.hold);
        assert_eq!(
            parsed.launch.command,
            Some(vec!["htop".to_string(), "--version".to_string()])
        );
        assert_eq!(parsed.gtk_args, vec!["limux-host"]);
    }

    #[test]
    fn rejects_missing_values_and_empty_exec() {
        assert!(parse_host_args(["limux-host", "-e"]).is_err());
        assert!(parse_host_args(["limux-host", "--"]).is_err());
        assert!(parse_host_args(["limux-host", "--working-directory"]).is_err());
        assert!(parse_host_args(["limux-host", "--working-directory="]).is_err());
        assert!(parse_host_args(["limux-host", "--app-id"]).is_err());
        assert!(parse_host_args(["limux-host", "--app-id="]).is_err());
        assert!(parse_host_args(["limux-host", "--title"]).is_err());
    }

    #[test]
    fn resolves_valid_and_invalid_application_ids() {
        let valid = LaunchOptions {
            app_id: Some("org.omarchy.btop".to_string()),
            ..LaunchOptions::default()
        };
        let (id, warning) = valid
            .resolve_application_id("dev.limux.linux", libadwaita::gio::Application::id_is_valid);
        assert_eq!(id, "org.omarchy.btop");
        assert!(warning.is_none());

        let tui_float = LaunchOptions {
            app_id: Some("TUI.float".to_string()),
            ..LaunchOptions::default()
        };
        let (id, warning) = tui_float
            .resolve_application_id("dev.limux.linux", libadwaita::gio::Application::id_is_valid);
        assert_eq!(id, "TUI.float");
        assert!(warning.is_none());

        let invalid = LaunchOptions {
            app_id: Some("single-word".to_string()),
            ..LaunchOptions::default()
        };
        let (id, warning) = invalid
            .resolve_application_id("dev.limux.linux", libadwaita::gio::Application::id_is_valid);
        assert_eq!(id, "dev.limux.linux");
        assert!(warning.is_some());
    }
}
