mod app_config;
mod browser_link;
mod browser_sandbox;
mod control_bridge;
mod ghostty_config;
mod gui_hooks;
mod ime;
mod input_seats;
mod keybind_editor;
mod layout_state;
mod link_uri;
mod omarchy_theme;
mod pane;
mod session_store;
mod settings_editor;
mod shortcut_config;
mod split_tree;
mod ssh_dialog;
mod ssh_helpers;
mod ssh_hosts;
mod ssh_session;
mod ssh_transfer;
mod tab_activity;
mod terminal;
mod terminal_font;
mod window;
mod workspace_color;
mod workspace_group;
mod x11_cursor_errors;

use adw::prelude::*;
use libadwaita as adw;
use limux_protocol::launch_options::parse_launch_args;
use std::cell::{Cell, OnceCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

pub(crate) const APP_ID: &str = "dev.limux.linux";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Append a value to an environment variable (comma-separated), or set it.
fn append_env(key: &str, value: &str) {
    match std::env::var(key) {
        Ok(existing) if !existing.is_empty() => {
            std::env::set_var(key, format!("{existing},{value}"));
        }
        _ => {
            std::env::set_var(key, value);
        }
    }
}

fn has_ghostty_terminfo(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };

    ["terminfo/g/ghostty", "terminfo/x/xterm-ghostty"]
        .iter()
        .any(|entry| parent.join(entry).is_file())
}

fn is_ghostty_resources_dir(path: &Path) -> bool {
    path.is_dir()
        && ["themes", "shell-integration"]
            .iter()
            .all(|entry| path.join(entry).is_dir())
        && has_ghostty_terminfo(path)
}

fn ghostty_resources_candidates(exe_dir: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    for ancestor in exe_dir.ancestors() {
        candidates.push(ancestor.join("share/limux/ghostty"));
        candidates.push(ancestor.join("share/ghostty"));
        candidates.push(ancestor.join("ghostty/zig-out/share/ghostty"));
    }

    candidates.push(PathBuf::from("/usr/local/share/ghostty"));
    candidates.push(PathBuf::from("/usr/share/ghostty"));

    candidates
}

fn resolve_ghostty_resources_dir(exe_path: &Path) -> Option<PathBuf> {
    let exe_dir = exe_path.parent()?;
    ghostty_resources_candidates(exe_dir)
        .into_iter()
        .find(|path| is_ghostty_resources_dir(path))
}

fn ghostty_terminfo_dir(resources_dir: &Path) -> Option<PathBuf> {
    resources_dir.parent().map(|parent| parent.join("terminfo"))
}

fn set_env_path_if_missing_or_invalid(
    key: &str,
    path: Option<PathBuf>,
    validator: impl Fn(&Path) -> bool,
) {
    let has_valid_existing = std::env::var_os(key)
        .map(PathBuf::from)
        .is_some_and(|existing| validator(&existing));

    if has_valid_existing {
        return;
    }

    if let Some(path) = path.filter(|candidate| validator(candidate)) {
        std::env::set_var(key, path);
    }
}

fn set_ghostty_runtime_env_for_exe(exe_path: &Path) {
    let Some(resources_dir) = resolve_ghostty_resources_dir(exe_path) else {
        return;
    };

    set_env_path_if_missing_or_invalid(
        "GHOSTTY_RESOURCES_DIR",
        Some(resources_dir.clone()),
        is_ghostty_resources_dir,
    );
    set_env_path_if_missing_or_invalid(
        "TERMINFO",
        ghostty_terminfo_dir(&resources_dir),
        has_ghostty_terminfo,
    );
    set_env_path_if_missing_or_invalid(
        "GHOSTTY_SHELL_INTEGRATION_XDG_DIR",
        Some(resources_dir.join("shell-integration")),
        |candidate| candidate.is_dir(),
    );
}

fn set_ghostty_runtime_env() {
    let Some(exe_path) = std::env::current_exe().ok() else {
        return;
    };

    set_ghostty_runtime_env_for_exe(&exe_path);
}

fn sanitize_terminal_child_env() {
    // Limux is often launched from another TUI agent session. NO_COLOR belongs
    // to that launcher process, not to future shells inside this terminal app.
    std::env::remove_var("NO_COLOR");
}

/// A standalone terminal belongs to no workspace. One started from inside a
/// pane must not pass on that pane's identity or socket, or `limux` commands
/// run in it would act on the pane. Call this before any thread starts.
fn clear_inherited_workspace_env() {
    for name in [
        "LIMUX_WORKSPACE_ID",
        "LIMUX_SURFACE_ID",
        "LIMUX_PANE_ID",
        "LIMUX_TAB_ID",
        "LIMUX_SOCKET",
        "LIMUX_SOCKET_PATH",
    ] {
        std::env::remove_var(name);
    }
}

/// The application ID to register: the requested one, or Limux's own when GTK
/// would reject it.
fn resolve_application_id(requested: Option<&str>) -> &str {
    let Some(requested) = requested else {
        return APP_ID;
    };
    if adw::gio::Application::id_is_valid(requested) {
        return requested;
    }
    eprintln!(
        "limux: ignoring invalid --app-id '{requested}' (must be a valid D-Bus application ID with at least two dot-separated segments); using '{APP_ID}'"
    );
    APP_ID
}

const PIXBUF_MODULE_FILE: &str = "GDK_PIXBUF_MODULE_FILE";

/// The variables this process changes for itself, as they were at launch.
pub(crate) fn launch_environment() -> &'static [(&'static str, Option<String>)] {
    static LAUNCH_ENVIRONMENT: OnceLock<Vec<(&str, Option<String>)>> = OnceLock::new();
    LAUNCH_ENVIRONMENT.get_or_init(|| {
        ["GDK_DEBUG", "GDK_DISABLE", PIXBUF_MODULE_FILE]
            .map(|name| (name, std::env::var(name).ok()))
            .into()
    })
}

/// Let children find their own image loaders. gdk-pixbuf reads the launcher's
/// list once, so read it now and drop the variable. Call this before any thread
/// starts.
fn release_pixbuf_module_file() {
    if std::env::var("LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE_SET").as_deref() == Ok("0") {
        gtk4::gdk_pixbuf::Pixbuf::formats();
        std::env::remove_var(PIXBUF_MODULE_FILE);
    }
}

/// The user's values of the variables that the launcher or this process set for
/// the GTK host. `None`: the user had none.
pub(crate) fn original_child_environment() -> Vec<(&'static str, Option<String>)> {
    const RESTORE_VARS: &[(&str, &str, &str)] = &[
        (
            "LD_LIBRARY_PATH",
            "LIMUX_ORIGINAL_LD_LIBRARY_PATH",
            "LIMUX_ORIGINAL_LD_LIBRARY_PATH_SET",
        ),
        (
            PIXBUF_MODULE_FILE,
            "LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE",
            "LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE_SET",
        ),
        (
            "WEBKIT_EXEC_PATH",
            "LIMUX_ORIGINAL_WEBKIT_EXEC_PATH",
            "LIMUX_ORIGINAL_WEBKIT_EXEC_PATH_SET",
        ),
        (
            "WEBKIT_INJECTED_BUNDLE_PATH",
            "LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH",
            "LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH_SET",
        ),
        (
            "GBM_BACKENDS_PATH",
            "LIMUX_ORIGINAL_GBM_BACKENDS_PATH",
            "LIMUX_ORIGINAL_GBM_BACKENDS_PATH_SET",
        ),
        (
            "LIBGL_DRIVERS_PATH",
            "LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH",
            "LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH_SET",
        ),
    ];

    let from_launcher = RESTORE_VARS
        .iter()
        .filter(|(_, _, marker)| std::env::var(marker).is_ok())
        .map(|(target, value_key, marker)| {
            let value = (std::env::var(marker).ok().as_deref() == Some("1"))
                .then(|| std::env::var(value_key).unwrap_or_default());
            (*target, value)
        });
    let from_this_process = launch_environment()
        .iter()
        .filter(|(name, value)| *name != PIXBUF_MODULE_FILE && std::env::var(name).ok() != *value)
        .cloned();
    from_launcher.chain(from_this_process).collect()
}

pub(crate) fn terminal_child_environment_overrides() -> Vec<(String, String)> {
    // A terminal's environment can set a variable but not unset it. Libraries
    // read an empty value of these as a path, so the terminal keeps the host's:
    // none for the loaders, and the distribution's own directories for the drivers.
    const KEPT_WHEN_UNSET: [&str; 3] = [
        PIXBUF_MODULE_FILE,
        "GBM_BACKENDS_PATH",
        "LIBGL_DRIVERS_PATH",
    ];

    original_child_environment()
        .into_iter()
        .filter(|(name, value)| value.is_some() || !KEPT_WHEN_UNSET.contains(name))
        .map(|(name, value)| (name.to_string(), value.unwrap_or_default()))
        .collect()
}

fn gtk_runtime_version() -> (u32, u32, u32) {
    unsafe {
        (
            gtk4::ffi::gtk_get_major_version(),
            gtk4::ffi::gtk_get_minor_version(),
            gtk4::ffi::gtk_get_micro_version(),
        )
    }
}

fn gtk_runtime_at_least(major: u32, minor: u32, micro: u32) -> bool {
    gtk_runtime_version() >= (major, minor, micro)
}

/// Configure the embedded renderer before GTK initializes, including in tests.
fn prepare_ghostty_runtime() {
    limux_ghostty_sys::ensure_glad_symbols_linked();
    launch_environment();

    // Ghostty requires desktop OpenGL, not GLES. Must set the GTK renderer
    // environment before GTK initializes, and the exact knobs differ by GTK
    // runtime version. Match Ghostty's GTK logic closely here so modern GTK
    // doesn't warn about removed GDK_DEBUG values.
    if gtk_runtime_at_least(4, 16, 0) {
        append_env("GDK_DISABLE", "gles-api,vulkan");
    } else if gtk_runtime_at_least(4, 14, 0) {
        append_env("GDK_DEBUG", "gl-disable-gles,vulkan-disable");
    } else {
        append_env("GDK_DEBUG", "vulkan-disable");
    }

    // Embedded Ghostty needs a resources directory to resolve named themes,
    // terminfo, and shell integration. Prefer Limux-bundled resources but
    // fall back to common system Ghostty install locations.
    set_ghostty_runtime_env();
}

fn main() {
    if let Some(code) = browser_sandbox::run_if_requested() {
        std::process::exit(code);
    }
    let args: Vec<String> = std::env::args().collect();
    let parsed_args = match parse_launch_args(args.get(1..).unwrap_or_default()) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("limux: {error}");
            std::process::exit(2);
        }
    };
    if parsed_args
        .other
        .iter()
        .any(|arg| arg == "--version" || arg == "-v")
    {
        println!("Limux {VERSION}");
        return;
    }

    prepare_ghostty_runtime();
    release_pixbuf_module_file();
    sanitize_terminal_child_env();
    if parsed_args.options.is_standalone_terminal() {
        clear_inherited_workspace_env();
    }
    // Snapshot browser runtime flags before stripping the launcher sentinel so
    // shells never inherit it while deferring the WebKit sandbox probe until a
    // browser surface is actually requested.
    browser_sandbox::capture_launch_env();
    std::env::remove_var("LIMUX_APPIMAGE_WEBKIT_UNAVAILABLE");

    // Initialize Ghostty before GTK app starts
    terminal::init_ghostty();

    let app = adw::Application::builder()
        .application_id(resolve_application_id(
            parsed_args.options.app_id.as_deref(),
        ))
        .flags(adw::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let input_seat_bridge = Rc::new(OnceCell::new());
    let input_seat_bridge_for_activate = Rc::clone(&input_seat_bridge);
    let launch_options = parsed_args.options;
    let exit_status = Rc::new(Cell::new(0));
    let exit_status_for_activate = Rc::clone(&exit_status);
    app.connect_activate(move |app| {
        if input_seat_bridge_for_activate.get().is_none() {
            let bridge = gtk4::gdk::Display::default()
                .and_then(|display| input_seats::InputSeatRemovalBridge::install(&display));
            let _ = input_seat_bridge_for_activate.set(bridge);
        }
        if launch_options.is_standalone_terminal() {
            window::build_standalone_terminal_window(
                app,
                &launch_options,
                &exit_status_for_activate,
            );
        } else {
            window::build_window(app);
        }
    });
    let gtk_args: Vec<String> = args.into_iter().take(1).chain(parsed_args.other).collect();
    app.run_with_args(&gtk_args);
    browser_sandbox::cancel_and_join_on_shutdown();
    if exit_status.get() != 0 {
        std::process::exit(exit_status.get());
    }
}

#[cfg(test)]
pub(crate) static GHOSTTY_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct GhosttyEnvGuard {
        resources: Option<std::ffi::OsString>,
        terminfo: Option<std::ffi::OsString>,
        shell_integration: Option<std::ffi::OsString>,
    }

    impl GhosttyEnvGuard {
        fn capture() -> Self {
            Self {
                resources: std::env::var_os("GHOSTTY_RESOURCES_DIR"),
                terminfo: std::env::var_os("TERMINFO"),
                shell_integration: std::env::var_os("GHOSTTY_SHELL_INTEGRATION_XDG_DIR"),
            }
        }
    }

    impl Drop for GhosttyEnvGuard {
        fn drop(&mut self) {
            match self.resources.take() {
                Some(value) => std::env::set_var("GHOSTTY_RESOURCES_DIR", value),
                None => std::env::remove_var("GHOSTTY_RESOURCES_DIR"),
            }
            match self.terminfo.take() {
                Some(value) => std::env::set_var("TERMINFO", value),
                None => std::env::remove_var("TERMINFO"),
            }
            match self.shell_integration.take() {
                Some(value) => std::env::set_var("GHOSTTY_SHELL_INTEGRATION_XDG_DIR", value),
                None => std::env::remove_var("GHOSTTY_SHELL_INTEGRATION_XDG_DIR"),
            }
        }
    }

    fn with_ghostty_env<R>(test: impl FnOnce() -> R) -> R {
        let _lock = GHOSTTY_ENV_LOCK
            .lock()
            .expect("ghostty env test lock poisoned");
        let _guard = GhosttyEnvGuard::capture();
        test()
    }

    fn temp_path(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos();
        std::env::temp_dir().join(format!("limux-{label}-{}-{nanos}", std::process::id()))
    }

    struct EnvGuard {
        values: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvGuard {
        fn capture(keys: &[&'static str]) -> Self {
            Self {
                values: keys
                    .iter()
                    .map(|key| (*key, std::env::var_os(key)))
                    .collect(),
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.values.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn sanitize_terminal_child_env_removes_no_color() {
        let original = std::env::var_os("NO_COLOR");
        std::env::set_var("NO_COLOR", "1");

        sanitize_terminal_child_env();

        assert!(std::env::var_os("NO_COLOR").is_none());
        match original {
            Some(value) => std::env::set_var("NO_COLOR", value),
            None => std::env::remove_var("NO_COLOR"),
        }
    }

    #[test]
    fn standalone_terminals_do_not_inherit_a_parent_pane() {
        let _lock = GHOSTTY_ENV_LOCK
            .lock()
            .expect("terminal env test lock poisoned");
        let names = [
            "LIMUX_WORKSPACE_ID",
            "LIMUX_SURFACE_ID",
            "LIMUX_PANE_ID",
            "LIMUX_TAB_ID",
            "LIMUX_SOCKET",
            "LIMUX_SOCKET_PATH",
        ];
        let _guard = EnvGuard::capture(&names);
        for name in names {
            std::env::set_var(name, "parent");
        }

        clear_inherited_workspace_env();

        for name in names {
            assert!(std::env::var_os(name).is_none(), "{name} leaked");
        }
    }

    #[test]
    fn application_id_falls_back_when_the_requested_one_is_invalid() {
        assert_eq!(resolve_application_id(None), APP_ID);
        assert_eq!(resolve_application_id(Some("TUI.float")), "TUI.float");
        assert_eq!(resolve_application_id(Some("single-word")), APP_ID);
    }

    #[test]
    fn terminal_child_environment_overrides_restore_appimage_values() {
        let _lock = GHOSTTY_ENV_LOCK
            .lock()
            .expect("terminal env test lock poisoned");
        let _guard = EnvGuard::capture(&[
            "LD_LIBRARY_PATH",
            "LIMUX_ORIGINAL_LD_LIBRARY_PATH",
            "LIMUX_ORIGINAL_LD_LIBRARY_PATH_SET",
            "GDK_PIXBUF_MODULE_FILE",
            "LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE",
            "LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE_SET",
            "WEBKIT_EXEC_PATH",
            "LIMUX_ORIGINAL_WEBKIT_EXEC_PATH",
            "LIMUX_ORIGINAL_WEBKIT_EXEC_PATH_SET",
            "WEBKIT_INJECTED_BUNDLE_PATH",
            "LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH",
            "LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH_SET",
            "GBM_BACKENDS_PATH",
            "LIMUX_ORIGINAL_GBM_BACKENDS_PATH",
            "LIMUX_ORIGINAL_GBM_BACKENDS_PATH_SET",
            "LIBGL_DRIVERS_PATH",
            "LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH",
            "LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH_SET",
        ]);

        std::env::set_var("LD_LIBRARY_PATH", "/tmp/.mount_Limux/usr/lib");
        std::env::set_var("LIMUX_ORIGINAL_LD_LIBRARY_PATH", "/host/lib");
        std::env::set_var("LIMUX_ORIGINAL_LD_LIBRARY_PATH_SET", "1");
        std::env::set_var("GDK_PIXBUF_MODULE_FILE", "/tmp/.mount_Limux/pixbuf.cache");
        std::env::set_var("LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE", "");
        std::env::set_var("LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE_SET", "0");
        std::env::set_var(
            "WEBKIT_EXEC_PATH",
            "/tmp/.mount_Limux/usr/lib/webkitgtk-6.0",
        );
        std::env::set_var("LIMUX_ORIGINAL_WEBKIT_EXEC_PATH", "/host/webkit");
        std::env::set_var("LIMUX_ORIGINAL_WEBKIT_EXEC_PATH_SET", "1");
        std::env::set_var(
            "WEBKIT_INJECTED_BUNDLE_PATH",
            "/tmp/.mount_Limux/usr/lib/webkitgtk-6.0/injected-bundle",
        );
        std::env::set_var("LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH", "");
        std::env::set_var("LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH_SET", "0");
        std::env::set_var("GBM_BACKENDS_PATH", "/usr/lib/gbm");
        std::env::set_var("LIMUX_ORIGINAL_GBM_BACKENDS_PATH", "");
        std::env::set_var("LIMUX_ORIGINAL_GBM_BACKENDS_PATH_SET", "0");
        std::env::set_var("LIBGL_DRIVERS_PATH", "/usr/lib/dri");
        std::env::set_var("LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH", "/host/dri");
        std::env::set_var("LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH_SET", "1");

        let overrides = terminal_child_environment_overrides();

        assert!(overrides.contains(&("LD_LIBRARY_PATH".to_string(), "/host/lib".to_string())));
        assert!(overrides.contains(&("WEBKIT_EXEC_PATH".to_string(), "/host/webkit".to_string())));
        assert!(overrides.contains(&("WEBKIT_INJECTED_BUNDLE_PATH".to_string(), String::new())));
        assert!(overrides.contains(&("LIBGL_DRIVERS_PATH".to_string(), "/host/dri".to_string())));
        // gdk-pixbuf and Mesa would read an empty value as a path.
        for name in ["GDK_PIXBUF_MODULE_FILE", "GBM_BACKENDS_PATH"] {
            assert!(!overrides.iter().any(|(overridden, _)| overridden == name));
        }
        let original = original_child_environment();
        assert!(original.contains(&("GDK_PIXBUF_MODULE_FILE", None)));
        assert!(original.contains(&("GBM_BACKENDS_PATH", None)));
    }

    #[test]
    fn children_get_the_gdk_renderer_flags_from_before_launch() {
        let _lock = GHOSTTY_ENV_LOCK
            .lock()
            .expect("terminal env test lock poisoned");
        let _guard = EnvGuard::capture(&["GDK_DEBUG", "GDK_DISABLE"]);
        for (name, at_launch) in launch_environment() {
            if *name == "GDK_PIXBUF_MODULE_FILE" {
                continue;
            }
            let overridden = || {
                terminal_child_environment_overrides()
                    .into_iter()
                    .find(|(overridden, _)| overridden == name)
                    .map(|(_, value)| value)
            };
            match at_launch {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
            assert_eq!(overridden(), None);
            append_env(name, "vulkan");
            assert_eq!(overridden(), Some(at_launch.clone().unwrap_or_default()));
            assert!(original_child_environment().contains(&(name, at_launch.clone())));
        }
    }

    #[test]
    fn resolves_app_specific_bundled_resources_next_to_executable() {
        let root = temp_path("resources");
        let exe_dir = root.join("bin");
        let themes_dir = root.join("share/limux/ghostty/themes");
        let shell_integration_dir = root.join("share/limux/ghostty/shell-integration");
        let terminfo_file = root.join("share/limux/terminfo/g/ghostty");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&themes_dir).unwrap();
        fs::create_dir_all(&shell_integration_dir).unwrap();
        fs::create_dir_all(terminfo_file.parent().unwrap()).unwrap();
        fs::write(&terminfo_file, b"ghostty").unwrap();

        let exe = exe_dir.join("limux");
        let resolved = resolve_ghostty_resources_dir(&exe).unwrap();
        assert_eq!(resolved, root.join("share/limux/ghostty"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolves_dev_checkout_resources_from_target_binary() {
        let root = temp_path("dev-resources");
        let exe_dir = root.join("target/release");
        let themes_dir = root.join("ghostty/zig-out/share/ghostty/themes");
        let shell_integration_dir = root.join("ghostty/zig-out/share/ghostty/shell-integration");
        let terminfo_file = root.join("ghostty/zig-out/share/terminfo/x/xterm-ghostty");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&themes_dir).unwrap();
        fs::create_dir_all(&shell_integration_dir).unwrap();
        fs::create_dir_all(terminfo_file.parent().unwrap()).unwrap();
        fs::write(&terminfo_file, b"xterm-ghostty").unwrap();

        let exe = exe_dir.join("limux");
        let resolved = resolve_ghostty_resources_dir(&exe).unwrap();
        assert_eq!(resolved, root.join("ghostty/zig-out/share/ghostty"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_resource_dirs_without_sibling_terminfo() {
        let root = temp_path("missing-terminfo");
        let resources_dir = root.join("ghostty/zig-out/share/ghostty");
        let themes_dir = resources_dir.join("themes");
        let shell_integration_dir = resources_dir.join("shell-integration");
        fs::create_dir_all(&themes_dir).unwrap();
        fs::create_dir_all(&shell_integration_dir).unwrap();

        assert!(!is_ghostty_resources_dir(&resources_dir));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn derives_terminfo_dir_from_resources_dir() {
        let resources_dir = PathBuf::from("/usr/share/limux/ghostty");
        assert_eq!(
            ghostty_terminfo_dir(&resources_dir),
            Some(PathBuf::from("/usr/share/limux/terminfo"))
        );
    }

    #[test]
    fn replaces_invalid_inherited_runtime_env_with_resolved_paths() {
        with_ghostty_env(|| {
            let root = temp_path("env-override");
            let exe_dir = root.join("target/release");
            let resources_dir = root.join("ghostty/zig-out/share/ghostty");
            let themes_dir = resources_dir.join("themes");
            let shell_integration_dir = resources_dir.join("shell-integration");
            let terminfo_dir = root.join("ghostty/zig-out/share/terminfo");
            let terminfo_file = terminfo_dir.join("x/xterm-ghostty");
            fs::create_dir_all(&exe_dir).unwrap();
            fs::create_dir_all(&themes_dir).unwrap();
            fs::create_dir_all(&shell_integration_dir).unwrap();
            fs::create_dir_all(terminfo_file.parent().unwrap()).unwrap();
            fs::write(&terminfo_file, b"xterm-ghostty").unwrap();

            std::env::set_var("GHOSTTY_RESOURCES_DIR", "/app/share/limux/ghostty");
            std::env::set_var("TERMINFO", "/app/share/limux/terminfo");
            std::env::set_var(
                "GHOSTTY_SHELL_INTEGRATION_XDG_DIR",
                "/app/share/limux/ghostty/shell-integration",
            );

            let exe = exe_dir.join("limux");
            set_ghostty_runtime_env_for_exe(&exe);

            assert_eq!(
                std::env::var_os("GHOSTTY_RESOURCES_DIR"),
                Some(resources_dir.into_os_string())
            );
            assert_eq!(
                std::env::var_os("TERMINFO"),
                Some(terminfo_dir.into_os_string())
            );
            assert_eq!(
                std::env::var_os("GHOSTTY_SHELL_INTEGRATION_XDG_DIR"),
                Some(shell_integration_dir.into_os_string())
            );

            fs::remove_dir_all(root).unwrap();
        });
    }

    #[test]
    fn preserves_valid_existing_runtime_env_paths() {
        with_ghostty_env(|| {
            let root = temp_path("env-preserve");
            let exe_dir = root.join("target/release");
            let resources_dir = root.join("ghostty/zig-out/share/ghostty");
            let themes_dir = resources_dir.join("themes");
            let shell_integration_dir = resources_dir.join("shell-integration");
            let terminfo_dir = root.join("ghostty/zig-out/share/terminfo");
            let terminfo_file = terminfo_dir.join("x/xterm-ghostty");
            fs::create_dir_all(&exe_dir).unwrap();
            fs::create_dir_all(&themes_dir).unwrap();
            fs::create_dir_all(&shell_integration_dir).unwrap();
            fs::create_dir_all(terminfo_file.parent().unwrap()).unwrap();
            fs::write(&terminfo_file, b"xterm-ghostty").unwrap();

            std::env::set_var("GHOSTTY_RESOURCES_DIR", &resources_dir);
            std::env::set_var("TERMINFO", &terminfo_dir);
            std::env::set_var("GHOSTTY_SHELL_INTEGRATION_XDG_DIR", &shell_integration_dir);

            let exe = exe_dir.join("limux");
            set_ghostty_runtime_env_for_exe(&exe);

            assert_eq!(
                std::env::var_os("GHOSTTY_RESOURCES_DIR"),
                Some(resources_dir.into_os_string())
            );
            assert_eq!(
                std::env::var_os("TERMINFO"),
                Some(terminfo_dir.into_os_string())
            );
            assert_eq!(
                std::env::var_os("GHOSTTY_SHELL_INTEGRATION_XDG_DIR"),
                Some(shell_integration_dir.into_os_string())
            );

            fs::remove_dir_all(root).unwrap();
        });
    }
}
