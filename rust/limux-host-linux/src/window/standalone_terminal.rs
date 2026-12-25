use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use gtk4 as gtk;
use libadwaita as adw;
use limux_protocol::launch_options::LaunchOptions;

use crate::app_config;
use crate::pane::exit_hold::{
    build_exit_notice, exit_disposition, exit_message, ExitDisposition, ExitSeen,
};
use crate::shortcut_config::{self, ResolvedShortcutConfig, ShortcutCommand};
use crate::terminal::{ChildExit, TerminalCallbacks, TerminalHandle, TerminalOptions};

use super::{
    app_css, apply_appearance, apply_window_background_class, attach_unix_signal_handler,
    compositor_provides_decorations, gnome_interface_settings, resolve_system_prefers_dark,
    sanitize_background_opacity, shortcut_dispatch_propagation, shortcut_match_from_key_press,
    sync_ghostty_color_scheme_for_config, PortalColorSchemePreference,
};

const STANDALONE_DEFAULT_WIDTH: i32 = 900;
const STANDALONE_DEFAULT_HEIGHT: i32 = 600;
const DEFAULT_STANDALONE_TITLE: &str = "Limux";

fn resolve_standalone_working_directory(requested: Option<&Path>) -> Option<PathBuf> {
    let requested = requested.and_then(|path| match std::path::absolute(path) {
        Ok(path) if path.is_dir() => Some(path),
        _ => {
            eprintln!(
                "limux: cannot open directory {}; using the current one",
                path.display()
            );
            None
        }
    });
    requested
        .or_else(|| std::env::current_dir().ok())
        .or_else(dirs::home_dir)
}

/// Whether the window stays open, with a notice, once its process has ended:
/// always for `--hold`, otherwise for the failures a watched workspace
/// terminal is held for. `None` is the terminal closing itself.
fn holds_exit(exit: Option<ChildExit>, hold: bool) -> bool {
    exit.is_some() && (hold || exit_disposition(exit, ExitSeen::Watched) != ExitDisposition::Close)
}

/// What the process returns for its command's `code`. Ending an interactive
/// shell is not a failure, whatever its last command returned.
fn process_exit_status(code: u32, runs_command: bool) -> i32 {
    if runs_command {
        i32::try_from(code).unwrap_or(1)
    } else {
        0
    }
}

/// True in a Hyprland session, whose tiling layouts have no use for a client
/// title bar. `HYPRLAND_INSTANCE_SIGNATURE` can outlive its session in the
/// systemd user environment, so it only counts without a named desktop.
fn session_is_hyprland(current_desktop: Option<&str>, instance_signature: Option<&str>) -> bool {
    match current_desktop.filter(|desktop| !desktop.is_empty()) {
        Some(desktop) => desktop
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("hyprland")),
        None => instance_signature.is_some_and(|signature| !signature.is_empty()),
    }
}

/// Without a title bar the window could not be named, moved or closed with
/// the mouse, unless the compositor draws one or tiles without them.
fn wants_title_bar(compositor_decorates: bool, hyprland: bool) -> bool {
    !compositor_decorates && !hyprland
}

fn build_title_bar(window: &adw::ApplicationWindow) -> adw::HeaderBar {
    let title_bar = adw::HeaderBar::new();
    window
        .bind_property("fullscreened", &title_bar, "visible")
        .sync_create()
        .invert_boolean()
        .build();
    title_bar
}

/// Build an ephemeral, single-pane terminal window for `xdg-terminal-exec` /
/// `-e` / `--working-directory` / `--app-id` / `--title` / `--hold` launches.
///
/// Unlike the primary workspace manager window, a standalone terminal window:
/// - has no sidebar or tabs, and only a plain title bar, if any;
/// - never reads or writes `session.json`;
/// - never binds the primary `limux.sock` control socket;
/// - propagates OSC 2 terminal title updates to the window title unless
///   `--title` was explicitly provided; and
/// - closes when its process exits, unless it failed right away or `--hold`
///   was set. A command's exit code goes to `exit_status`.
pub(crate) fn build_standalone_terminal_window(
    app: &adw::Application,
    launch: &LaunchOptions,
    exit_status: &Rc<Cell<i32>>,
) {
    let display = gtk::gdk::Display::default().expect("display");
    let gnome_interface_settings = gnome_interface_settings();
    let system_prefers_dark = Rc::new(Cell::new(resolve_system_prefers_dark(
        PortalColorSchemePreference::Unknown,
        gnome_interface_settings.as_ref(),
    )));

    let loaded_config = app_config::load();
    for warning in &loaded_config.warnings {
        eprintln!("limux: {warning}");
    }
    crate::terminal::apply_terminal_font_config(&loaded_config.config.terminal_font, false);
    let config = Rc::new(RefCell::new(loaded_config.config));
    let background_opacity =
        sanitize_background_opacity(crate::terminal::ghostty_background_opacity());

    let shortcuts = Rc::new(shortcut_config::load_shortcuts_for_display(&display));
    for warning in &shortcuts.warnings {
        eprintln!("limux: {warning}");
    }

    let provider = gtk::CssProvider::new();
    let all_css = app_css(background_opacity, &config.borrow());
    provider.load_from_data(&all_css);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let style_manager = adw::StyleManager::default();
    apply_appearance(
        &style_manager,
        system_prefers_dark.get(),
        &config.borrow().appearance,
    );

    let explicit_title = launch.title.clone();
    let initial_title = explicit_title
        .as_deref()
        .unwrap_or(DEFAULT_STANDALONE_TITLE);
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(initial_title)
        .default_width(STANDALONE_DEFAULT_WIDTH)
        .default_height(STANDALONE_DEFAULT_HEIGHT)
        .build();
    apply_window_background_class(&window, background_opacity);

    {
        let config = config.clone();
        let system_prefers_dark = system_prefers_dark.clone();
        style_manager.connect_dark_notify(move |style_manager| {
            sync_ghostty_color_scheme_for_config(
                style_manager,
                system_prefers_dark.get(),
                &config.borrow().appearance,
            );
        });
    }

    let reload_visuals: Rc<dyn Fn()> = {
        let window = window.downgrade();
        let provider = provider.clone();
        let config = config.clone();
        let style_manager = style_manager.clone();
        let system_prefers_dark = system_prefers_dark.clone();
        Rc::new(move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            let cfg = config.borrow().clone();
            let omarchy_active = crate::omarchy_theme::is_omarchy_active(cfg.appearance.ui_theme);
            crate::terminal::reload_config(omarchy_active);
            let opacity =
                sanitize_background_opacity(crate::terminal::ghostty_background_opacity());
            apply_window_background_class(&window, opacity);
            apply_appearance(&style_manager, system_prefers_dark.get(), &cfg.appearance);
            provider.load_from_data(&app_css(opacity, &cfg));
        })
    };

    let omarchy_watcher =
        if crate::omarchy_theme::should_watch_omarchy(config.borrow().appearance.ui_theme) {
            let reload = reload_visuals.clone();
            let config = config.clone();
            Some(crate::omarchy_theme::OmarchyThemeWatcher::start(
                move || {
                    if config.borrow().appearance.ui_theme != app_config::UiTheme::Default {
                        reload();
                    }
                },
            ))
        } else {
            None
        };
    let omarchy_watcher = Rc::new(RefCell::new(omarchy_watcher));

    let reload_signal = {
        let reload = reload_visuals.clone();
        attach_unix_signal_handler(libc::SIGUSR2, move || {
            reload();
            glib::ControlFlow::Continue
        })
    };
    let reload_signal = Rc::new(RefCell::new(reload_signal));

    let cwd = resolve_standalone_working_directory(launch.working_directory.as_deref());
    let cwd_str = cwd.as_deref().and_then(|path| path.to_str());

    let on_title_changed = {
        let window = window.downgrade();
        let lock_title = explicit_title.is_some();
        Box::new(move |title: &str| {
            if lock_title || title.is_empty() {
                return;
            }
            if let Some(window) = window.upgrade() {
                window.set_title(Some(title));
            }
        })
    };

    let terminal_overlay = gtk::Overlay::new();
    terminal_overlay.set_vexpand(true);

    let on_close = {
        let window = window.downgrade();
        let terminal_overlay = terminal_overlay.downgrade();
        let exit_status = Rc::clone(exit_status);
        let hold = launch.hold;
        let runs_command = launch.command.is_some();
        // Ghostty reports exit while SURFACE_MAP is borrowed; closing the
        // window frees the surface, so defer onto the main loop.
        Box::new(move |exit: Option<ChildExit>| {
            if let Some(exit) = exit {
                exit_status.set(process_exit_status(exit.code, runs_command));
            }
            let window = window.clone();
            let terminal_overlay = terminal_overlay.clone();
            glib::idle_add_local_once(move || {
                let Some(window) = window.upgrade() else {
                    return;
                };
                match (exit, terminal_overlay.upgrade()) {
                    (Some(exit), Some(overlay)) if holds_exit(Some(exit), hold) => {
                        let window = window.downgrade();
                        let notice = build_exit_notice(
                            &exit_message(exit.code),
                            "Close this window",
                            move || {
                                if let Some(window) = window.upgrade() {
                                    window.close();
                                }
                            },
                        );
                        overlay.add_overlay(&notice.root);
                        notice.close_button.grab_focus();
                    }
                    _ => window.close(),
                }
            });
        })
    };

    let copy_selection_to_clipboard = {
        let config = config.clone();
        Box::new(move || config.borrow().clipboard.copy_selection_to_clipboard)
    };

    let saved_font_size = config.borrow().font_size;
    let terminal = crate::terminal::create_terminal(
        cwd_str,
        TerminalOptions {
            saved_font_size,
            startup_argv: launch.command.clone(),
            extra_env: crate::terminal_child_environment_overrides(),
            ..TerminalOptions::default()
        },
        TerminalCallbacks {
            on_title_changed,
            on_close,
            on_open_url: Box::new(|url, _| {
                crate::pane::open_url_in_external_browser(url);
            }),
            copy_selection_to_clipboard,
            in_workspace: false,
            ..TerminalCallbacks::disconnected()
        },
    );

    install_standalone_key_capture(&window, &terminal.handle, &shortcuts);

    terminal_overlay.set_child(Some(&terminal.root));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let compositor_decorates = compositor_provides_decorations();
    let hyprland = session_is_hyprland(
        std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref(),
    );
    if wants_title_bar(compositor_decorates, hyprland) {
        content.append(&build_title_bar(&window));
    }
    content.append(&terminal_overlay);
    window.set_content(Some(&content));

    {
        let handle = terminal.handle.clone();
        let omarchy_watcher = omarchy_watcher.clone();
        let reload_signal = reload_signal.clone();
        window.connect_close_request(move |_| {
            if let Some(watcher) = omarchy_watcher.borrow_mut().take() {
                watcher.stop();
            }
            if let Some(source_id) = reload_signal.borrow_mut().take() {
                source_id.remove();
            }
            handle.shutdown();
            glib::Propagation::Proceed
        });
    }

    window.present();

    if compositor_decorates {
        if let Some(surface) = window.surface() {
            if let Ok(toplevel) = surface.downcast::<gtk::gdk::Toplevel>() {
                toplevel.set_decorated(true);
            }
        }
    }

    let handle = terminal.handle.clone();
    glib::idle_add_local_once(move || {
        handle.focus_surface();
    });
}

fn install_standalone_key_capture(
    window: &adw::ApplicationWindow,
    handle: &TerminalHandle,
    shortcuts: &Rc<ResolvedShortcutConfig>,
) {
    let key_controller = gtk::EventControllerKey::new();
    key_controller.set_propagation_phase(gtk::PropagationPhase::Capture);

    let window_weak = window.downgrade();
    let handle = handle.clone();
    let shortcuts = shortcuts.clone();
    key_controller.connect_key_pressed(move |controller, keyval, keycode, modifier| {
        let group = controller
            .current_event()
            .and_then(|event| event.downcast::<gtk::gdk::KeyEvent>().ok())
            .map(|event| event.layout() as i32);
        let matched = shortcut_match_from_key_press(
            &shortcuts,
            || controller.widget().map(|widget| widget.display()),
            keyval,
            keycode,
            modifier,
            group,
        )
        .map(|matched| dispatch_standalone_shortcut(&window_weak, &handle, matched.command))
        .unwrap_or(false);

        shortcut_dispatch_propagation(matched)
    });

    window.add_controller(key_controller);
}

fn dispatch_standalone_shortcut(
    window: &glib::WeakRef<adw::ApplicationWindow>,
    handle: &TerminalHandle,
    command: ShortcutCommand,
) -> bool {
    match command {
        ShortcutCommand::TerminalCopy => handle.copy_selection_to_clipboard(),
        ShortcutCommand::TerminalPaste => handle.perform_binding_action("paste_from_clipboard"),
        ShortcutCommand::TerminalClearScrollback => handle.perform_binding_action("clear_screen"),
        ShortcutCommand::TerminalIncreaseFontSize => {
            handle.perform_binding_action("increase_font_size:1")
        }
        ShortcutCommand::TerminalDecreaseFontSize => {
            handle.perform_binding_action("decrease_font_size:1")
        }
        ShortcutCommand::TerminalResetFontSize => handle.perform_binding_action("reset_font_size"),
        ShortcutCommand::ToggleFullscreen => {
            let Some(window) = window.upgrade() else {
                return false;
            };
            if window.is_fullscreen() {
                window.unfullscreen();
            } else {
                window.fullscreen();
            }
            true
        }
        ShortcutCommand::QuitApp => {
            if let Some(window) = window.upgrade() {
                window.close();
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn exit(code: u32, runtime_ms: u64) -> Option<ChildExit> {
        Some(ChildExit {
            code,
            runtime: Duration::from_millis(runtime_ms),
        })
    }

    #[test]
    fn only_quick_failures_and_hold_keep_the_window() {
        assert!(holds_exit(exit(127, 5), false), "command not found");
        assert!(!holds_exit(exit(0, 5), false));
        assert!(!holds_exit(exit(1, 60_000), false));
        assert!(holds_exit(exit(0, 60_000), true));
        assert!(holds_exit(exit(1, 60_000), true));
        assert!(!holds_exit(None, true), "the terminal closed itself");
    }

    #[test]
    fn exit_status_is_the_commands_but_not_a_shells() {
        assert_eq!(process_exit_status(7, true), 7);
        assert_eq!(process_exit_status(0, true), 0);
        assert_eq!(process_exit_status(u32::MAX, true), 1);
        assert_eq!(process_exit_status(130, false), 0);
    }

    #[test]
    fn working_directory_is_absolute_and_falls_back_when_missing() {
        let current = std::env::current_dir().unwrap();
        let resolve = |path: &str| resolve_standalone_working_directory(Some(Path::new(path)));
        assert_eq!(resolve("."), Some(current.clone()));
        assert_eq!(resolve("src"), Some(current.join("src")));
        assert_eq!(resolve("/"), Some(PathBuf::from("/")));
        assert_eq!(resolve("/no/such/directory"), Some(current.clone()));
        assert_eq!(resolve_standalone_working_directory(None), Some(current));
    }

    #[test]
    fn title_bar_everywhere_but_hyprland_and_compositor_decorations() {
        assert!(wants_title_bar(false, false));
        assert!(!wants_title_bar(true, false));
        assert!(!wants_title_bar(false, true));
    }

    #[test]
    fn hyprland_is_the_current_desktop_not_a_stale_signature() {
        assert!(session_is_hyprland(Some("Hyprland"), None));
        assert!(session_is_hyprland(Some("wlroots:hyprland"), None));
        assert!(session_is_hyprland(None, Some("abc_123")));
        assert!(session_is_hyprland(Some(""), Some("abc_123")));
        assert!(!session_is_hyprland(Some("GNOME"), Some("abc_123")));
        assert!(!session_is_hyprland(None, None));
        assert!(!session_is_hyprland(None, Some("")));
    }
}
