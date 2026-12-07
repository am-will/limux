use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use gtk4 as gtk;
use libadwaita as adw;

use crate::app_config;
use crate::launch_options::LaunchOptions;
use crate::shortcut_config::{self, ResolvedShortcutConfig, ShortcutCommand};
use crate::terminal::{TerminalCallbacks, TerminalHandle, TerminalOptions};

use super::{
    app_css, apply_appearance, apply_window_background_class, attach_unix_signal_handler,
    compositor_provides_decorations, gnome_interface_settings, resolve_system_prefers_dark,
    sanitize_background_opacity, shortcut_dispatch_propagation, shortcut_match_from_key_press,
    sync_ghostty_color_scheme_for_config, PortalColorSchemePreference,
};

const STANDALONE_DEFAULT_WIDTH: i32 = 900;
const STANDALONE_DEFAULT_HEIGHT: i32 = 600;
const DEFAULT_STANDALONE_TITLE: &str = "Limux";

fn resolve_standalone_working_directory(requested: Option<&std::path::Path>) -> Option<PathBuf> {
    requested
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .or_else(dirs::home_dir)
}

/// Build an ephemeral, single-pane terminal window for `xdg-terminal-exec` /
/// `-e` / `--app-id` / `--title` / `--hold` invocations.
///
/// Unlike the primary workspace manager window, a standalone terminal window:
/// - has no top bar, sidebar, or tab chrome;
/// - never reads or writes `session.json`;
/// - never binds the primary `limux.sock` control socket;
/// - propagates OSC 2 terminal title updates to the window title unless
///   `--title` was explicitly provided; and
/// - closes automatically when its command exits unless `--hold` was set.
pub(super) fn build_standalone_terminal_window(app: &adw::Application, launch: &LaunchOptions) {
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

    let on_close = {
        let window = window.downgrade();
        // Ghostty reports exit while SURFACE_MAP is borrowed; closing the
        // window frees the surface, so defer onto the main loop.
        Box::new(move |_| {
            let window = window.clone();
            glib::idle_add_local_once(move || {
                if let Some(window) = window.upgrade() {
                    window.close();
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
            wait_after_command: launch.hold,
            ..TerminalOptions::default()
        },
        TerminalCallbacks {
            on_title_changed,
            on_close,
            on_open_url: Box::new(|url, _| {
                crate::pane::open_url_in_external_browser(url);
            }),
            copy_selection_to_clipboard,
            ..TerminalCallbacks::disconnected()
        },
    );

    install_standalone_key_capture(&window, &terminal.handle, &shortcuts);

    window.set_content(Some(&terminal.root));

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

    if compositor_provides_decorations() {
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
