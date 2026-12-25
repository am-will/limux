use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use shell_quote::Bash;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStringExt;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use limux_ghostty_sys::*;

use crate::app_config::LinkOpenDestination;
use crate::link_uri;
use crate::shortcut_config::NormalizedShortcut;

mod clipboard;
mod context_menu;
mod flatpak;
mod image_paste;
mod image_staging;
mod input_keys;
mod output_activity;
#[cfg(test)]
mod ssh_notification_tests;
mod wakeup;
use clipboard::{
    ghostty_confirm_read_clipboard_cb, ghostty_read_clipboard_cb, ghostty_write_clipboard_cb,
};
pub(crate) use context_menu::broadcast_binding_action;
use context_menu::*;
pub(crate) use image_paste::ImagePasteDestination;
pub(crate) use input_keys::CLIPBOARD_TOAST_CSS;
use input_keys::*;

// ---------------------------------------------------------------------------
// Global Ghostty app singleton
// ---------------------------------------------------------------------------

struct GhosttyState {
    app: ghostty_app_t,
    background_opacity: std::sync::atomic::AtomicU64,
}

// Safety: ghostty_app_t is thread-safe for the operations we perform
unsafe impl Send for GhosttyState {}
unsafe impl Sync for GhosttyState {}

static GHOSTTY_LIB_INIT: OnceLock<()> = OnceLock::new();
static GHOSTTY: OnceLock<GhosttyState> = OnceLock::new();
static CURRENT_COLOR_SCHEME: AtomicI32 = AtomicI32::new(GHOSTTY_COLOR_SCHEME_LIGHT);
static CURRENT_SCROLLBAR_ENABLED: AtomicBool = AtomicBool::new(true);
static CURRENT_OMARCHY_THEME_ENABLED: AtomicBool = AtomicBool::new(false);
static CURRENT_AUTOSTART_SHELL_KIND: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(1);
static CURRENT_TERMINAL_FONT: LazyLock<Mutex<crate::terminal_font::TerminalFontConfig>> =
    LazyLock::new(|| Mutex::new(crate::terminal_font::TerminalFontConfig::default()));
static BASE_GHOSTTY_FONT_DEFAULTS: LazyLock<
    Mutex<Option<crate::ghostty_config::GhosttyFontDefaults>>,
> = LazyLock::new(|| Mutex::new(None));
static GHOSTTY_WAKEUP: LazyLock<wakeup::Wakeup> = LazyLock::new(wakeup::Wakeup::default);
static EMPTY_CLIPBOARD_TEXT: [u8; 1] = [0];

type TitleChangedCallback = dyn Fn(&str);
type PwdChangedCallback = dyn Fn(&str);
type DesktopNotificationCallback = dyn Fn(&str, &str, bool);
type BellCallback = dyn Fn(bool);
type OpenUrlCallback = dyn Fn(&str, LinkOpenRequest);
type VoidCallback = dyn Fn();
type WidgetCallback = dyn Fn(&gtk::Widget);
type IdentityCallback = dyn Fn() -> TerminalIdentity;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkOpenRequest {
    Configured,
    Destination(LinkOpenDestination),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalIdentity {
    pub workspace_id: Option<String>,
    pub surface_id: String,
}

/// Vertical pixel gap between the cursor and the bottom edge of the hover
/// URL preview popover. Roughly the height of a large accessibility cursor
/// so the popover stays visible even when the user has a >32 px pointer
/// skin enabled.
const LINK_PREVIEW_CURSOR_Y_GAP: i32 = 14;

/// Per-surface state, stored in a global registry keyed by surface pointer.
struct SurfaceEntry {
    // Embedded Ghostty borrows config.command; keep its allocation alive until
    // after ghostty_surface_free, just like the callback userdata below.
    _startup_command: Option<CString>,
    identity: SurfaceIdentity,
    output_activity: std::sync::Arc<output_activity::OutputActivity>,
    output_callbacks: Rc<RefCell<TerminalCallbacks>>,
    gl_area: gtk::GLArea,
    toast_overlay: gtk::Overlay,
    scrollbar: gtk::Scrollbar,
    scrollbar_adjustment: gtk::Adjustment,
    scrollbar_syncing: Rc<Cell<bool>>,
    scrollbar_state: Cell<Option<ScrollbarMetrics>>,
    scrollbar_applied: Cell<Option<ScrollbarMetrics>>,
    scrollbar_dirty: Cell<bool>,
    scrollbar_flush_timer: RefCell<Option<glib::SourceId>>,
    on_title_changed: Option<Box<TitleChangedCallback>>,
    on_pwd_changed: Option<Box<PwdChangedCallback>>,
    on_desktop_notification: Option<Box<DesktopNotificationCallback>>,
    on_bell: Option<Box<BellCallback>>,
    on_open_url: Option<Rc<OpenUrlCallback>>,
    on_close: Option<Box<dyn Fn(Option<ChildExit>)>>,
    exit_reported: Cell<bool>,
    hold_config_error: bool,
    clipboard_context: *mut ClipboardContext,
    // Hover URL preview for OSC 8 hyperlinks. The popover is a child of
    // `gl_area` so it inherits libadwaita's popover styling — matching the
    // right-click context menu by construction.
    link_popover: gtk::Popover,
    link_label: gtk::Label,
    last_link_url: RefCell<Option<String>>,
    last_popover_point: Rc<Cell<Option<(i32, i32)>>>,
    cursor_pos: Rc<Cell<(f64, f64)>>,
    mouse_cursor: Cell<MouseCursorState>,
    last_display_size: Cell<Option<(u32, u32, u32)>>,
    resize_deferred: Cell<bool>,
}

struct ClipboardContext {
    surface: Cell<ghostty_surface_t>,
    callbacks: Rc<RefCell<TerminalCallbacks>>,
    url_probe: RefCell<Option<String>>,
    url_probe_active: Cell<bool>,
}

const SCROLLBAR_STREAM_COALESCE_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ScrollbarMetrics {
    total: u64,
    offset: u64,
    len: u64,
    visible: bool,
}

impl ScrollbarMetrics {
    fn is_at_bottom(self) -> bool {
        self.offset.saturating_add(self.len) >= self.total
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ClipboardWritePolicy {
    write_clipboard: bool,
    write_primary: bool,
    show_toast: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MouseCursorState {
    shape: ghostty_action_mouse_shape_e,
    visible: bool,
}

impl Default for MouseCursorState {
    fn default() -> Self {
        Self {
            shape: GHOSTTY_MOUSE_SHAPE_TEXT,
            visible: true,
        }
    }
}

impl MouseCursorState {
    fn update_shape(self, shape: ghostty_action_mouse_shape_e) -> Self {
        Self { shape, ..self }
    }

    fn update_visibility(self, visibility: ghostty_action_mouse_visibility_e) -> Self {
        Self {
            visible: visibility != GHOSTTY_MOUSE_HIDDEN,
            ..self
        }
    }

    fn gtk_cursor_name(self) -> &'static str {
        if self.visible {
            gtk_cursor_name_for_ghostty_shape(self.shape)
        } else {
            "none"
        }
    }
}

#[derive(Clone, Copy)]
enum MouseCursorUpdate {
    Shape(ghostty_action_mouse_shape_e),
    Visibility(ghostty_action_mouse_visibility_e),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SurfaceIdentity {
    surface_key: usize,
    generation: u64,
}

#[derive(Default)]
struct SurfaceIdentityRegistry {
    next_generation: u64,
    active_generations: HashMap<usize, u64>,
}

impl SurfaceIdentityRegistry {
    fn register(&mut self, surface_key: usize) -> SurfaceIdentity {
        self.next_generation = self.next_generation.wrapping_add(1);
        let identity = SurfaceIdentity {
            surface_key,
            generation: self.next_generation,
        };
        self.active_generations
            .insert(surface_key, identity.generation);
        identity
    }

    fn current(&self, surface_key: usize) -> Option<SurfaceIdentity> {
        self.active_generations
            .get(&surface_key)
            .copied()
            .map(|generation| SurfaceIdentity {
                surface_key,
                generation,
            })
    }

    fn is_current(&self, identity: SurfaceIdentity) -> bool {
        self.current(identity.surface_key) == Some(identity)
    }

    fn unregister(&mut self, identity: SurfaceIdentity) {
        if self.is_current(identity) {
            self.active_generations.remove(&identity.surface_key);
        }
    }
}

thread_local! {
    static SURFACE_MAP: RefCell<HashMap<usize, SurfaceEntry>> = RefCell::new(HashMap::new());
    // Bounded to the static set of Ghostty cursor names; ManuallyDrop avoids
    // running g_object_unref on GdkCursor during TLS exit after GTK/Wayland teardown.
    static CURSOR_CACHE: RefCell<std::mem::ManuallyDrop<HashMap<&'static str, Option<gtk::gdk::Cursor>>>> =
        RefCell::new(std::mem::ManuallyDrop::new(HashMap::new()));
    static LAYOUT_ANIMATIONS_ACTIVE: Cell<usize> = const { Cell::new(0) };
}

/// RAII guard that defers intermediate terminal grid resizes (`SIGWINCH` /
/// reflow) while a smooth container animation such as the sidebar slide runs,
/// flushing each affected terminal once when the animation finishes.
pub(crate) struct LayoutAnimationGuard;

pub(crate) fn begin_layout_animation() -> LayoutAnimationGuard {
    LAYOUT_ANIMATIONS_ACTIVE.with(|count| count.set(count.get().saturating_add(1)));
    LayoutAnimationGuard
}

fn layout_animation_active() -> bool {
    LAYOUT_ANIMATIONS_ACTIVE.with(|count| count.get() > 0)
}

fn flush_deferred_surface_resizes() {
    let pending: Vec<(ghostty_surface_t, gtk::GLArea)> = SURFACE_MAP.with(|map| {
        map.borrow()
            .iter()
            .filter_map(|(&key, entry)| {
                let was_deferred = entry.resize_deferred.replace(false);
                (was_deferred && entry.gl_area.is_mapped())
                    .then(|| (key as ghostty_surface_t, entry.gl_area.clone()))
            })
            .collect()
    });
    for (surface, gl_area) in pending {
        refresh_surface_display(surface, &gl_area);
    }
}

impl Drop for LayoutAnimationGuard {
    fn drop(&mut self) {
        let finished = LAYOUT_ANIMATIONS_ACTIVE.with(|count| {
            let next = count.get().saturating_sub(1);
            count.set(next);
            next == 0
        });
        if finished {
            flush_deferred_surface_resizes();
        }
    }
}

static SURFACE_IDENTITIES: OnceLock<Mutex<SurfaceIdentityRegistry>> = OnceLock::new();

fn surface_identity_registry() -> &'static Mutex<SurfaceIdentityRegistry> {
    SURFACE_IDENTITIES.get_or_init(|| Mutex::new(SurfaceIdentityRegistry::default()))
}

fn register_surface_identity(surface_key: usize) -> SurfaceIdentity {
    surface_identity_registry()
        .lock()
        .expect("surface identity registry poisoned")
        .register(surface_key)
}

fn current_surface_identity(surface_key: usize) -> Option<SurfaceIdentity> {
    surface_identity_registry()
        .lock()
        .expect("surface identity registry poisoned")
        .current(surface_key)
}

fn unregister_surface_identity(identity: SurfaceIdentity) {
    surface_identity_registry()
        .lock()
        .expect("surface identity registry poisoned")
        .unregister(identity);
}

#[derive(Clone)]
pub struct TerminalHandle {
    surface_cell: Rc<RefCell<Option<ghostty_surface_t>>>,
    output_activity_enabled: Rc<Cell<bool>>,
    clipboard_context_cell: Rc<Cell<*mut ClipboardContext>>,
    shutting_down: Rc<Cell<bool>>,
    background_realize: Rc<BackgroundRealizeState>,
    gl_area: gtk::GLArea,
    link_popover: gtk::Popover,
    search_bar: gtk::SearchBar,
    search_entry: gtk::SearchEntry,
    callbacks: Rc<RefCell<TerminalCallbacks>>,
    pane_ime: Rc<crate::ime::PaneIme>,
    motion_coalescer: Rc<MotionCoalescer>,
    signal_handlers: Rc<RefCell<Vec<(glib::Object, glib::SignalHandlerId)>>>,
    controllers: Rc<RefCell<Vec<gtk::EventController>>>,
    /// When input last came through the control socket (`limux send`,
    /// `send-key`): a script or agent driving this terminal.
    driven_at: Rc<Cell<Option<std::time::Instant>>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalHealth {
    pub realized: bool,
    pub process_exited: bool,
    pub columns: u16,
    pub rows: u16,
    pub width_px: u32,
    pub height_px: u32,
}

#[derive(Default)]
struct BackgroundRealizeState {
    requested: Cell<bool>,
    suppress_focus: Cell<bool>,
}

impl BackgroundRealizeState {
    fn realize(&self, gl_area: &gtk::GLArea, shutting_down: &Cell<bool>) {
        if shutting_down.get() || gl_area.is_realized() {
            self.requested.set(false);
            return;
        }
        // Split rebuilds and tab moves can temporarily unroot a live terminal.
        // Its root notification retries the request after reparenting completes.
        self.requested.set(gl_area.root().is_none());
        if self.requested.get() {
            return;
        }
        let suppressed = self.suppress_focus.replace(true);
        gl_area.realize();
        self.suppress_focus.set(suppressed);
    }
}

impl TerminalHandle {
    /// Float a widget over the terminal (e.g. the exited-process banner). It
    /// goes away with the terminal widget. Returns false without an overlay.
    pub(crate) fn add_overlay(&self, widget: &gtk::Widget) -> bool {
        let Some(overlay) = self
            .gl_area
            .ancestor(gtk::Overlay::static_type())
            .and_downcast::<gtk::Overlay>()
        else {
            return false;
        };
        overlay.add_overlay(widget);
        true
    }

    /// Start a rooted terminal without mapping it or changing input ownership.
    pub(crate) fn realize_in_background(&self) {
        self.background_realize
            .realize(&self.gl_area, &self.shutting_down);
    }

    /// Start the terminal unless it already runs. A terminal in a workspace or
    /// tab that was never shown has no process yet. False while a split or a
    /// tab move keeps it out of the window.
    pub(crate) fn ensure_started(&self) -> bool {
        if self.surface_cell.borrow().is_none() {
            self.realize_in_background();
        }
        self.surface_cell.borrow().is_some()
    }

    /// Note input sent through the control socket.
    pub fn note_driven_input(&self) {
        self.driven_at.set(Some(std::time::Instant::now()));
    }

    /// Whether the control socket sent input within `window`.
    pub fn driven_within(&self, window: std::time::Duration) -> bool {
        self.driven_at
            .get()
            .is_some_and(|at| at.elapsed() <= window)
    }

    pub fn set_output_activity_enabled(&self, enabled: bool) {
        self.output_activity_enabled.set(enabled);
        if let Some(surface) = *self.surface_cell.borrow() {
            SURFACE_MAP.with(|map| {
                if let Some(entry) = map.borrow().get(&(surface as usize)) {
                    entry.output_activity.set_enabled(enabled);
                }
            });
        }
    }
    #[cfg(test)]
    pub(crate) fn build_context_menu_for_test(&self) -> gtk::Popover {
        let overlay = self
            .gl_area
            .ancestor(gtk::Overlay::static_type())
            .and_downcast::<gtk::Overlay>()
            .expect("terminal overlay");
        build_terminal_context_menu(
            &self.gl_area,
            &overlay,
            *self.surface_cell.borrow(),
            &self.callbacks,
            10.0,
            10.0,
            0,
        )
    }

    #[cfg(test)]
    pub(crate) fn live_font_size_for_test(&self) -> Option<f32> {
        let surface = (*self.surface_cell.borrow())?;
        Some(unsafe { ghostty_surface_font_size(surface) })
    }

    #[cfg(test)]
    pub(crate) fn resolve_font_cluster_json_for_test(
        &self,
        cluster: &str,
        bold: bool,
        italic: bool,
    ) -> Option<serde_json::Value> {
        let surface = (*self.surface_cell.borrow())?;
        let raw = unsafe {
            ghostty_surface_font_resolve_json(
                surface,
                cluster.as_ptr().cast::<c_char>(),
                cluster.len(),
                bold,
                italic,
                1,
            )
        };
        let parsed = if raw.ptr.is_null() || raw.len == 0 {
            None
        } else {
            let bytes = unsafe { std::slice::from_raw_parts(raw.ptr.cast::<u8>(), raw.len) };
            serde_json::from_slice(bytes).ok()
        };
        unsafe { ghostty_string_free(raw) };
        parsed
    }

    pub fn replace_callbacks(&self, callbacks: TerminalCallbacks) {
        if !self.shutting_down.get() {
            *self.callbacks.borrow_mut() = callbacks;
        }
    }

    pub fn shutdown(&self) {
        if self.shutting_down.replace(true) {
            return;
        }

        for (object, handler) in self.signal_handlers.borrow_mut().drain(..) {
            object.disconnect(handler);
        }
        for controller in self.controllers.borrow_mut().drain(..) {
            self.gl_area.remove_controller(&controller);
        }
        self.motion_coalescer.cancel_and_clear();
        self.pane_ime.detach();

        if let Some(surface) = self.surface_cell.borrow_mut().take() {
            free_terminal_surface(surface, &self.clipboard_context_cell, &self.gl_area);
        } else {
            let clipboard_context = self.clipboard_context_cell.replace(ptr::null_mut());
            if !clipboard_context.is_null() {
                unsafe {
                    drop(Box::from_raw(clipboard_context));
                }
            }
        }

        // The hover preview is parented to the GL area so it can follow the
        // terminal during reparenting. Permanent shutdown must detach it as
        // well as hide it, otherwise GTK keeps a child attached while the
        // GLArea is finalized.
        self.link_popover.popdown();
        self.link_popover.unparent();

        *self.callbacks.borrow_mut() = TerminalCallbacks::disconnected();
    }

    pub fn is_mapped(&self) -> bool {
        self.gl_area.is_mapped()
    }

    pub fn focus_surface(&self) -> bool {
        self.refresh_display();
        self.gl_area.grab_focus();
        true
    }

    pub fn refresh_display(&self) {
        let Some(surface) = *self.surface_cell.borrow() else {
            self.gl_area.queue_render();
            return;
        };

        refresh_surface_display(surface, &self.gl_area);
    }

    pub fn perform_binding_action(&self, action: &str) -> bool {
        let surface = *self.surface_cell.borrow();
        if action == "paste_from_clipboard" {
            paste_clipboard(surface, &self.callbacks);
        } else {
            surface_action(surface, action);
        }
        surface.is_some()
    }

    pub fn copy_selection_to_clipboard(&self) -> bool {
        let Some(surface) = *self.surface_cell.borrow() else {
            return false;
        };
        if !unsafe { ghostty_surface_has_selection(surface) } {
            return false;
        }

        surface_action(Some(surface), "copy_to_clipboard");
        true
    }

    /// Inject text into the terminal surface for control-socket requests and
    /// drag/drop payloads. Ghostty treats this as pasted text, which matches
    /// the current control protocol semantics.
    pub fn send_text(&self, text: &str) -> bool {
        let Some(surface) = *self.surface_cell.borrow() else {
            return false;
        };

        unsafe {
            ghostty_surface_text(surface, text.as_ptr() as *const c_char, text.len());
        }
        true
    }

    pub fn send_key(&self, key: &str) -> bool {
        let Some(surface) = *self.surface_cell.borrow() else {
            return false;
        };

        let Ok(binding) = NormalizedShortcut::parse(key) else {
            return false;
        };
        let Some((keyval, modifier)) = gtk::accelerator_parse(binding.to_config_accel()) else {
            return false;
        };

        // A key needs BOTH halves, and supplying only one drops it silently.
        //
        // `keycode` — ghostty resolves the *physical* key from the hardware keycode
        // and does not fall back to the keyval. With `keycode: 0` it sees an
        // unidentified key and drops the event, so Enter, arrows, F-keys and
        // ctrl-chords never reach the PTY.
        //
        // `text` — ghostty writes ordinary printable input from the text field, not
        // from the keycode (see the comment on the GTK key controller below: "Ghostty
        // uses the text field for actual character input and the keycode for
        // bindings"). With `text` null, `send-key a` is encoded as a keypress that
        // produces no character, so it too vanishes.
        //
        // The GTK path gets `text` from the input method; a socket-injected key has
        // no IM behind it, so derive it here the same way GTK's fallback does.
        // `key_event_text` returns None for control characters, which is what we want:
        // Enter and ctrl-chords must be *encoded* by ghostty from the key + mods, not
        // written as literal bytes.
        let keycode = keycode_for_keyval(self.gl_area.upcast_ref(), keyval);
        let text_keyval =
            translated_keyval_for_keycode(self.gl_area.upcast_ref(), keyval, keycode, modifier);
        let text = StackKeyText::from_keyval(text_keyval);

        let mut press = translate_key_event(
            GHOSTTY_ACTION_PRESS,
            Some(self.gl_area.upcast_ref()),
            None,
            keyval,
            keycode,
            modifier,
        );
        // The stack buffer must outlive the ghostty call below; `text` owns it until the
        // end of this function.
        if let Some(text) = text.as_ref() {
            press.input.text = text.as_ptr();
        }

        // Release carries no text, matching the GTK controller.
        let release = translate_key_event(
            GHOSTTY_ACTION_RELEASE,
            Some(self.gl_area.upcast_ref()),
            None,
            keyval,
            keycode,
            modifier,
        );

        unsafe {
            ghostty_surface_key_with_key(surface, press.input, press.resolved_key);
            ghostty_surface_key_with_key(surface, release.input, release.resolved_key);
        }
        true
    }

    pub fn health(&self) -> TerminalHealth {
        let Some(surface) = *self.surface_cell.borrow() else {
            return TerminalHealth {
                realized: false,
                process_exited: false,
                columns: 0,
                rows: 0,
                width_px: 0,
                height_px: 0,
            };
        };

        let size = unsafe { ghostty_surface_size(surface) };
        TerminalHealth {
            realized: true,
            process_exited: unsafe { ghostty_surface_process_exited(surface) },
            columns: size.columns,
            rows: size.rows,
            width_px: size.width_px,
            height_px: size.height_px,
        }
    }

    #[cfg(test)]
    pub fn read_viewport_text(&self) -> Option<String> {
        self.read_text(false)
    }

    #[cfg(test)]
    pub fn read_text(&self, scrollback: bool) -> Option<String> {
        self.read_text_tail(scrollback, None)
    }

    pub fn read_text_tail(&self, scrollback: bool, max_lines: Option<usize>) -> Option<String> {
        if max_lines == Some(0) {
            return Some(String::new());
        }
        let Some(surface) = *self.surface_cell.borrow() else {
            return Some(String::new());
        };

        if scrollback {
            if let Some(limit) = max_lines {
                if let Some(bounded) = read_bounded_scrollback_tail(surface, limit) {
                    return Some(bounded);
                }
            }
        }

        let tag = if scrollback {
            GHOSTTY_POINT_SCREEN
        } else {
            GHOSTTY_POINT_VIEWPORT
        };
        let selection = ghostty_selection_s {
            top_left: ghostty_point_s {
                tag,
                coord: GHOSTTY_POINT_COORD_TOP_LEFT,
                x: 0,
                y: 0,
            },
            bottom_right: ghostty_point_s {
                tag,
                coord: GHOSTTY_POINT_COORD_BOTTOM_RIGHT,
                x: 0,
                y: 0,
            },
            rectangle: false,
        };
        let mut text = empty_ghostty_text();

        let has_text = unsafe { ghostty_surface_read_text(surface, selection, &mut text) };
        if !has_text || text.text.is_null() {
            return Some(String::new());
        }

        let bytes = unsafe { std::slice::from_raw_parts(text.text.cast::<u8>(), text.text_len) };
        let slice = match max_lines {
            Some(limit) => tail_lines_bytes(bytes, limit),
            None => bytes,
        };
        let output = String::from_utf8_lossy(slice).into_owned();
        unsafe { ghostty_surface_free_text(surface, &mut text) };
        Some(output)
    }

    pub fn show_find(&self) -> bool {
        self.search_bar.set_search_mode(true);
        self.search_entry.grab_focus();
        self.search_entry.select_region(0, -1);
        if !self.search_entry.text().is_empty() {
            self.apply_search_query(self.search_entry.text().as_str());
        }
        true
    }

    pub fn find_next(&self) -> bool {
        if !self.search_bar.is_search_mode() || self.search_entry.text().is_empty() {
            return false;
        }
        self.perform_binding_action("navigate_search:next")
    }

    pub fn find_previous(&self) -> bool {
        if !self.search_bar.is_search_mode() || self.search_entry.text().is_empty() {
            return false;
        }
        self.perform_binding_action("navigate_search:previous")
    }

    pub fn hide_find(&self) -> bool {
        if !self.search_bar.is_search_mode() {
            return false;
        }
        self.search_bar.set_search_mode(false);
        true
    }

    pub fn is_find_active(&self) -> bool {
        self.search_bar.is_search_mode()
    }

    pub fn use_selection_for_find(&self) -> bool {
        let selection = self.read_selection_text();
        if selection.is_empty() {
            return false;
        }

        self.search_bar.set_search_mode(true);
        self.search_entry.set_text(&selection);
        self.search_entry.grab_focus();
        self.search_entry.select_region(0, -1);
        self.apply_search_query(&selection);
        true
    }

    fn apply_search_query(&self, query: &str) -> bool {
        let surface = *self.surface_cell.borrow();
        surface_action(surface, &terminal_search_action(query));
        surface.is_some()
    }

    fn read_selection_text(&self) -> String {
        let Some(surface) = *self.surface_cell.borrow() else {
            return String::new();
        };

        let mut text = empty_ghostty_text();

        let has_selection = unsafe { ghostty_surface_read_selection(surface, &mut text) };
        if !has_selection || text.text.is_null() {
            return String::new();
        }

        let bytes = unsafe { std::slice::from_raw_parts(text.text.cast::<u8>(), text.text_len) };
        let selection = String::from_utf8_lossy(bytes).into_owned();
        unsafe { ghostty_surface_free_text(surface, &mut text) };
        selection
    }
}

fn track_signal<T>(
    handlers: &RefCell<Vec<(glib::Object, glib::SignalHandlerId)>>,
    object: &T,
    handler: glib::SignalHandlerId,
) where
    T: IsA<glib::Object> + Clone,
{
    handlers
        .borrow_mut()
        .push((object.clone().upcast(), handler));
}

fn empty_ghostty_text() -> ghostty_text_s {
    ghostty_text_s {
        tl_px_x: 0.0,
        tl_px_y: 0.0,
        offset_start: 0,
        offset_len: 0,
        text: ptr::null(),
        text_len: 0,
    }
}

pub struct TerminalWidget {
    pub root: gtk::Widget,
    pub handle: TerminalHandle,
}

fn terminal_search_action(query: &str) -> String {
    format!("search:{query}")
}

fn request_terminal_focus(gl_area: &gtk::GLArea, had_focus: &Cell<bool>) {
    had_focus.set(true);
    gl_area.grab_focus();
}

fn physical_size_for_allocation(
    logical_width: i32,
    logical_height: i32,
    scale_factor: i32,
) -> Option<(u32, u32, u32)> {
    let logical_width = u32::try_from(logical_width).ok()?;
    let logical_height = u32::try_from(logical_height).ok()?;
    let scale_factor = u32::try_from(scale_factor).ok()?;

    if logical_width == 0 || logical_height == 0 || scale_factor == 0 {
        return None;
    }

    let physical_width = logical_width.checked_mul(scale_factor)?;
    let physical_height = logical_height.checked_mul(scale_factor)?;
    Some((physical_width, physical_height, scale_factor))
}

fn display_size_change(prev: Option<(u32, u32, u32)>, next: (u32, u32, u32)) -> (bool, bool) {
    let scale_changed = prev.is_none_or(|(_, _, s)| s != next.2);
    let size_changed = prev.is_none_or(|(w, h, _)| w != next.0 || h != next.1);
    (scale_changed, size_changed)
}

fn sync_surface_display(surface: ghostty_surface_t, gl_area: &gtk::GLArea, force_refresh: bool) {
    let surface_key = surface as usize;
    let alloc = gl_area.allocation();
    let target =
        physical_size_for_allocation(alloc.width(), alloc.height(), gl_area.scale_factor());

    let (scale_changed, size_changed) = if let Some(next) = target {
        SURFACE_MAP.with(|map| {
            if let Some(entry) = map.borrow().get(&surface_key) {
                let (sc, sz) = display_size_change(entry.last_display_size.get(), next);
                if sc || sz {
                    entry.last_display_size.set(Some(next));
                }
                (sc, sz)
            } else {
                (true, true)
            }
        })
    } else {
        (false, false)
    };

    if let Some((width, height, scale_factor)) = target {
        if scale_changed {
            let scale = scale_factor as f64;
            unsafe { ghostty_surface_set_content_scale(surface, scale, scale) };
        }
        if size_changed {
            unsafe { ghostty_surface_set_size(surface, width, height) };
        }
    }

    if force_refresh || scale_changed || size_changed {
        unsafe { ghostty_surface_refresh(surface) };
        gl_area.queue_render();
    }
}

fn refresh_surface_display(surface: ghostty_surface_t, gl_area: &gtk::GLArea) {
    sync_surface_display(surface, gl_area, true);
}

/// Tracks whether Ghostty's renderer is realized for one surface.
///
/// `ghostty_surface_display_realized` is not idempotent: a second call with
/// no intervening unrealize replaces the renderer's swap chain without
/// freeing the old one, orphaning its render target and colour atlas
/// texture. The C export does not guard against that, so the host pairs the
/// two calls itself.
#[derive(Default)]
struct DisplayRealizeState {
    realized: Cell<bool>,
}

impl DisplayRealizeState {
    /// True when the caller must invoke `ghostty_surface_display_realized`.
    fn begin_realize(&self) -> bool {
        !self.realized.replace(true)
    }

    /// True when the caller must invoke `ghostty_surface_display_unrealized`.
    fn begin_unrealize(&self) -> bool {
        self.realized.replace(false)
    }

    /// Adopt the realized state a freshly created surface already carries,
    /// so its first unrealize is still forwarded.
    fn adopt_realized(&self) {
        self.realized.set(true);
    }
}

/// Realize Ghostty's renderer for a freshly realized `GLArea`, then resize.
///
/// Only the `realize` signal may call this. Every other path that needs the
/// surface to match the widget calls [`refresh_surface_display`], which
/// resizes without touching renderer lifetime.
fn refresh_realized_surface_display(
    surface: ghostty_surface_t,
    gl_area: &gtk::GLArea,
    display_realized: &DisplayRealizeState,
) {
    if gl_area.is_realized() {
        gl_area.make_current();
        if gl_area.error().is_none() && display_realized.begin_realize() {
            unsafe { ghostty_surface_display_realized(surface) };
        }
    }
    refresh_surface_display(surface, gl_area);
}

fn load_ghostty_config() -> ghostty_config_t {
    let terminal_font = CURRENT_TERMINAL_FONT
        .lock()
        .expect("terminal font lock poisoned")
        .clone();
    load_ghostty_config_with_font(&terminal_font)
}

fn ghostty_config_sets_theme(contents: Option<&str>) -> bool {
    contents
        .and_then(|contents| crate::ghostty_config::read_ghostty_value(contents, "theme"))
        .is_some_and(|value| {
            !crate::ghostty_config::strip_optional_quotes(&value)
                .trim()
                .is_empty()
        })
}

fn load_ghostty_config_with_font(
    terminal_font: &crate::terminal_font::TerminalFontConfig,
) -> ghostty_config_t {
    const OVERLAY_PATH: &[u8] = b"/limux/terminal-font.ghostty\0";

    unsafe {
        let mut config = ghostty_config_new();
        preload_limux_ghostty_defaults(config);
        ghostty_config_load_default_files(config);
        ghostty_config_load_recursive_files(config);
        let mut base_contents = serialized_config(config);
        if CURRENT_OMARCHY_THEME_ENABLED.load(Ordering::Relaxed)
            && !ghostty_config_sets_theme(base_contents.as_deref())
        {
            if let Some(omarchy_overlay) = crate::omarchy_theme::load_ghostty_theme_overlay() {
                ghostty_config_free(config);
                config = ghostty_config_new();
                preload_limux_ghostty_defaults(config);
                ghostty_config_load_string(
                    config,
                    omarchy_overlay.as_ptr().cast::<c_char>(),
                    omarchy_overlay.len(),
                    c"/limux/omarchy-theme.ghostty".as_ptr(),
                );
                ghostty_config_load_default_files(config);
                ghostty_config_load_recursive_files(config);
                base_contents = serialized_config(config);
            }
        }
        if let Some(contents) = base_contents.as_deref() {
            let defaults =
                crate::ghostty_config::GhosttyFontDefaults::from_config_contents(contents);
            *BASE_GHOSTTY_FONT_DEFAULTS
                .lock()
                .expect("base ghostty font defaults lock poisoned") = Some(defaults);
        }
        let mut applied_overlay = false;
        if !terminal_font.is_default() {
            let base_flags = if terminal_font.anti_aliased.is_some() {
                base_contents.as_deref().and_then(|contents| {
                    crate::ghostty_config::read_ghostty_value(contents, "freetype-load-flags")
                })
            } else {
                None
            };
            if let Some(overlay) = terminal_font.ghostty_overlay(base_flags.as_deref()) {
                ghostty_config_load_string(
                    config,
                    overlay.as_ptr().cast::<c_char>(),
                    overlay.len(),
                    OVERLAY_PATH.as_ptr().cast::<c_char>(),
                );
                applied_overlay = true;
            }
        }
        if flatpak::enabled() {
            let flatpak_contents = if applied_overlay {
                serialized_config(config)
            } else {
                base_contents
            };
            if let Some(contents) = flatpak_contents {
                flatpak::load_config(&contents);
            } else {
                eprintln!(
                    "limux: could not serialize Ghostty configuration for Flatpak host commands"
                );
                flatpak::config_unavailable();
            }
        }
        ghostty_config_finalize(config);
        // Resolve the autostart shell kind AFTER finalize() so Ghostty's
        // default shell resolution ($SHELL / passwd.shell) and themes are included.
        let finalized_contents = serialized_config(config);
        CURRENT_AUTOSTART_SHELL_KIND.store(
            autostart_shell_kind_from_contents(finalized_contents.as_deref()),
            Ordering::Relaxed,
        );
        config
    }
}

/// Default Ghostty keybinds for actions that `ghostty_action_cb` does not
/// implement. Defaults marked `performable` are not here: Ghostty already
/// passes those keys on when the action does nothing.
const UNSUPPORTED_DEFAULT_KEYBINDS: [&str; 14] = [
    "ctrl+,",           // open_config
    "ctrl+tab",         // next_tab
    "ctrl+shift+tab",   // previous_tab
    "ctrl+shift+n",     // new_window
    "ctrl+shift+w",     // close_tab
    "ctrl+shift+q",     // quit
    "alt+f4",           // close_window
    "ctrl+shift+t",     // new_tab
    "ctrl+shift+o",     // new_split:right
    "ctrl+shift+e",     // new_split:down
    "ctrl+shift+i",     // inspector:toggle
    "ctrl+enter",       // toggle_fullscreen
    "ctrl+shift+enter", // toggle_split_zoom
    "ctrl+shift+p",     // toggle_command_palette
];

/// Default to `epoll` on Linux so multi-tab Limux sessions do not leave dozens
/// of idle threads parked in `io_cqring_wait` (which inflates `/proc/pressure/io`
/// and `iowait`). Loaded before the user's Ghostty files so an explicit
/// `async-backend = io_uring` or `async-backend = auto` in user config wins.
const DEFAULT_LINUX_ASYNC_BACKEND: &str = "async-backend = epoll\n";

fn preload_limux_ghostty_defaults(config: ghostty_config_t) {
    unbind_unsupported_default_keybinds(config);
    unsafe {
        ghostty_config_load_string(
            config,
            DEFAULT_LINUX_ASYNC_BACKEND.as_ptr().cast::<c_char>(),
            DEFAULT_LINUX_ASYNC_BACKEND.len(),
            c"/limux/default-async-backend.ghostty".as_ptr(),
        );
    }
}

/// Let these keys reach the program in the terminal. Ghostty consumes a bound
/// key even when the host does not perform its action. Load this before the
/// user's files, so that their keybinds win.
fn unbind_unsupported_default_keybinds(config: ghostty_config_t) {
    let contents: String = UNSUPPORTED_DEFAULT_KEYBINDS
        .iter()
        .map(|trigger| format!("keybind = {trigger}=unbind\n"))
        .collect();
    unsafe {
        ghostty_config_load_string(
            config,
            contents.as_ptr().cast::<c_char>(),
            contents.len(),
            c"/limux/default-keybinds.ghostty".as_ptr(),
        );
    }
}

fn encode_autostart_shell_kind(kind: Option<crate::ghostty_config::AutostartShellKind>) -> u8 {
    match kind {
        None => 0,
        Some(crate::ghostty_config::AutostartShellKind::Posix) => 1,
        Some(crate::ghostty_config::AutostartShellKind::Fish) => 2,
        Some(crate::ghostty_config::AutostartShellKind::Nushell) => 3,
    }
}

fn decode_autostart_shell_kind(raw: u8) -> Option<crate::ghostty_config::AutostartShellKind> {
    match raw {
        1 => Some(crate::ghostty_config::AutostartShellKind::Posix),
        2 => Some(crate::ghostty_config::AutostartShellKind::Fish),
        3 => Some(crate::ghostty_config::AutostartShellKind::Nushell),
        _ => None,
    }
}

fn autostart_shell_kind_from_contents(contents: Option<&str>) -> u8 {
    let command = contents
        .and_then(|contents| crate::ghostty_config::read_ghostty_value(contents, "command"))
        .filter(|command| !command.trim().is_empty());
    let initial_command = contents
        .and_then(|contents| crate::ghostty_config::read_ghostty_value(contents, "initial-command"))
        .filter(|command| !command.trim().is_empty());

    encode_autostart_shell_kind(crate::ghostty_config::terminal_commands_autostart_shell(
        command.as_deref(),
        initial_command.as_deref(),
    ))
}

fn serialized_config(config: ghostty_config_t) -> Option<String> {
    let serialized = unsafe { ghostty_config_serialize(config) };
    let contents = if serialized.ptr.is_null() {
        None
    } else {
        let bytes =
            unsafe { std::slice::from_raw_parts(serialized.ptr.cast::<u8>(), serialized.len) };
        Some(String::from_utf8_lossy(bytes).into_owned())
    };
    unsafe { ghostty_string_free(serialized) };

    contents
}

fn ensure_ghostty_initialized() {
    GHOSTTY_LIB_INIT.get_or_init(|| unsafe {
        let rc = ghostty_init(0, ptr::null_mut());
        assert_eq!(rc, 0, "ghostty_init failed with status {rc}");
    });
}

/// Initialize the global Ghostty app. Must be called once before creating surfaces.
pub fn init_ghostty() {
    GHOSTTY.get_or_init(|| {
        ensure_ghostty_initialized();

        {
            let mut current = CURRENT_TERMINAL_FONT
                .lock()
                .expect("terminal font lock poisoned");
            if let Some(path) = crate::app_config::settings_path() {
                let loaded = crate::app_config::load_from_path(&path).config;
                if current.is_default() {
                    *current = loaded.terminal_font;
                }
                CURRENT_OMARCHY_THEME_ENABLED.store(
                    crate::omarchy_theme::is_omarchy_active(loaded.appearance.ui_theme),
                    Ordering::Relaxed,
                );
            } else {
                CURRENT_OMARCHY_THEME_ENABLED.store(
                    crate::omarchy_theme::is_omarchy_active(crate::app_config::UiTheme::default()),
                    Ordering::Relaxed,
                );
            }
        }

        let config = load_ghostty_config();
        let background_opacity = load_background_opacity(config);
        CURRENT_SCROLLBAR_ENABLED.store(load_scrollbar_enabled(config), Ordering::Relaxed);

        let runtime_config = ghostty_runtime_config_s {
            userdata: ptr::null_mut(),
            supports_selection_clipboard: true,
            wakeup_cb: ghostty_wakeup_cb,
            action_cb: ghostty_action_cb,
            read_clipboard_cb: ghostty_read_clipboard_cb,
            confirm_read_clipboard_cb: ghostty_confirm_read_clipboard_cb,
            write_clipboard_cb: ghostty_write_clipboard_cb,
            close_surface_cb: ghostty_close_surface_cb,
            tmux_control_cb: None,
        };

        let app = unsafe { ghostty_app_new(&runtime_config, config) };

        GhosttyState {
            app,
            background_opacity: std::sync::atomic::AtomicU64::new(background_opacity.to_bits()),
        }
    });
}

fn refresh_mapped_surfaces() {
    let surfaces: Vec<(ghostty_surface_t, gtk::GLArea)> = SURFACE_MAP.with(|map| {
        map.borrow()
            .iter()
            .filter(|(_, entry)| entry.gl_area.is_mapped())
            .map(|(&key, entry)| (key as ghostty_surface_t, entry.gl_area.clone()))
            .collect()
    });
    for (surface, gl_area) in surfaces {
        refresh_surface_display(surface, &gl_area);
    }
}

pub fn reload_config(omarchy_theme_enabled: bool) {
    CURRENT_OMARCHY_THEME_ENABLED.store(omarchy_theme_enabled, Ordering::Relaxed);
    let Some(state) = GHOSTTY.get() else {
        return;
    };
    let config = load_ghostty_config();
    let background_opacity = load_background_opacity(config);
    state
        .background_opacity
        .store(background_opacity.to_bits(), Ordering::Relaxed);
    CURRENT_SCROLLBAR_ENABLED.store(load_scrollbar_enabled(config), Ordering::Relaxed);
    unsafe {
        ghostty_app_update_config(state.app, config);
        ghostty_config_free(config);
    }
    refresh_mapped_surfaces();
}

pub fn apply_terminal_font_config(
    terminal_font: &crate::terminal_font::TerminalFontConfig,
    reset_zoom: bool,
) {
    init_ghostty();
    let sanitized = terminal_font.sanitized();
    let changed = {
        let mut current = CURRENT_TERMINAL_FONT
            .lock()
            .expect("terminal font lock poisoned");
        if *current == sanitized {
            false
        } else {
            *current = sanitized.clone();
            true
        }
    };
    if !changed && !reset_zoom {
        return;
    }

    if changed {
        let config = load_ghostty_config_with_font(&sanitized);
        CURRENT_SCROLLBAR_ENABLED.store(load_scrollbar_enabled(config), Ordering::Relaxed);
        let app = ghostty_app();
        unsafe {
            ghostty_app_update_config(app, config);
            ghostty_config_free(config);
        }
    }

    if reset_zoom {
        broadcast_binding_action("reset_font_size");
    }

    refresh_mapped_surfaces();
}

fn ghostty_app() -> ghostty_app_t {
    GHOSTTY.get().expect("ghostty not initialized").app
}

pub fn ghostty_background_opacity() -> f64 {
    init_ghostty();
    GHOSTTY
        .get()
        .map(|state| f64::from_bits(state.background_opacity.load(Ordering::Relaxed)))
        .unwrap_or(1.0)
}

pub(crate) fn terminal_autostart_shell_kind() -> Option<crate::ghostty_config::AutostartShellKind> {
    init_ghostty();
    decode_autostart_shell_kind(CURRENT_AUTOSTART_SHELL_KIND.load(Ordering::Relaxed))
}

fn load_background_opacity(config: ghostty_config_t) -> f64 {
    let mut opacity = 1.0_f64;
    let key = b"background-opacity";
    let loaded = unsafe {
        ghostty_config_get(
            config,
            (&mut opacity as *mut f64).cast::<c_void>(),
            key.as_ptr().cast::<c_char>(),
            key.len(),
        )
    };

    if loaded && opacity.is_finite() {
        opacity.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn load_scrollbar_enabled(config: ghostty_config_t) -> bool {
    let mut value: *const c_char = ptr::null();
    let key = b"scrollbar";
    let loaded = unsafe {
        ghostty_config_get(
            config,
            (&mut value as *mut *const c_char).cast::<c_void>(),
            key.as_ptr().cast::<c_char>(),
            key.len(),
        )
    };

    !loaded || value.is_null() || unsafe { std::ffi::CStr::from_ptr(value) }.to_bytes() != b"never"
}

fn ghostty_color_scheme_for_dark_mode(dark: bool) -> c_int {
    if dark {
        GHOSTTY_COLOR_SCHEME_DARK
    } else {
        GHOSTTY_COLOR_SCHEME_LIGHT
    }
}

fn current_ghostty_color_scheme() -> c_int {
    CURRENT_COLOR_SCHEME.load(Ordering::Relaxed)
}

fn gtk_cursor_name_for_ghostty_shape(shape: ghostty_action_mouse_shape_e) -> &'static str {
    match shape {
        GHOSTTY_MOUSE_SHAPE_DEFAULT => "default",
        GHOSTTY_MOUSE_SHAPE_CONTEXT_MENU => "context-menu",
        GHOSTTY_MOUSE_SHAPE_HELP => "help",
        GHOSTTY_MOUSE_SHAPE_POINTER => "pointer",
        GHOSTTY_MOUSE_SHAPE_PROGRESS => "progress",
        GHOSTTY_MOUSE_SHAPE_WAIT => "wait",
        GHOSTTY_MOUSE_SHAPE_CELL => "cell",
        GHOSTTY_MOUSE_SHAPE_CROSSHAIR => "crosshair",
        GHOSTTY_MOUSE_SHAPE_TEXT => "text",
        GHOSTTY_MOUSE_SHAPE_VERTICAL_TEXT => "vertical-text",
        GHOSTTY_MOUSE_SHAPE_ALIAS => "alias",
        GHOSTTY_MOUSE_SHAPE_COPY => "copy",
        GHOSTTY_MOUSE_SHAPE_MOVE => "move",
        GHOSTTY_MOUSE_SHAPE_NO_DROP => "no-drop",
        GHOSTTY_MOUSE_SHAPE_NOT_ALLOWED => "not-allowed",
        GHOSTTY_MOUSE_SHAPE_GRAB => "grab",
        GHOSTTY_MOUSE_SHAPE_GRABBING => "grabbing",
        GHOSTTY_MOUSE_SHAPE_ALL_SCROLL => "all-scroll",
        GHOSTTY_MOUSE_SHAPE_COL_RESIZE => "col-resize",
        GHOSTTY_MOUSE_SHAPE_ROW_RESIZE => "row-resize",
        GHOSTTY_MOUSE_SHAPE_N_RESIZE => "n-resize",
        GHOSTTY_MOUSE_SHAPE_E_RESIZE => "e-resize",
        GHOSTTY_MOUSE_SHAPE_S_RESIZE => "s-resize",
        GHOSTTY_MOUSE_SHAPE_W_RESIZE => "w-resize",
        GHOSTTY_MOUSE_SHAPE_NE_RESIZE => "ne-resize",
        GHOSTTY_MOUSE_SHAPE_NW_RESIZE => "nw-resize",
        GHOSTTY_MOUSE_SHAPE_SE_RESIZE => "se-resize",
        GHOSTTY_MOUSE_SHAPE_SW_RESIZE => "sw-resize",
        GHOSTTY_MOUSE_SHAPE_EW_RESIZE => "ew-resize",
        GHOSTTY_MOUSE_SHAPE_NS_RESIZE => "ns-resize",
        GHOSTTY_MOUSE_SHAPE_NESW_RESIZE => "nesw-resize",
        GHOSTTY_MOUSE_SHAPE_NWSE_RESIZE => "nwse-resize",
        GHOSTTY_MOUSE_SHAPE_ZOOM_IN => "zoom-in",
        GHOSTTY_MOUSE_SHAPE_ZOOM_OUT => "zoom-out",
        _ => "default",
    }
}

fn set_gtk_mouse_cursor(widget: &impl IsA<gtk::Widget>, state: MouseCursorState) {
    let name = state.gtk_cursor_name();
    let cursor = CURSOR_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .entry(name)
            .or_insert_with(|| gtk::gdk::Cursor::from_name(name, None))
            .clone()
    });
    widget.set_cursor(cursor.as_ref());
}

fn mouse_cursor_transition(
    prev: MouseCursorState,
    update: MouseCursorUpdate,
) -> Option<(MouseCursorState, bool)> {
    let next = match update {
        MouseCursorUpdate::Shape(shape) => prev.update_shape(shape),
        MouseCursorUpdate::Visibility(visibility) => prev.update_visibility(visibility),
    };
    if prev == next {
        return None;
    }
    Some((next, prev.gtk_cursor_name() != next.gtk_cursor_name()))
}

fn apply_mouse_cursor_state(entry: &SurfaceEntry, update: MouseCursorUpdate) -> bool {
    let Some((next, gtk_changed)) = mouse_cursor_transition(entry.mouse_cursor.get(), update)
    else {
        return false;
    };
    entry.mouse_cursor.set(next);
    if gtk_changed {
        set_gtk_mouse_cursor(&entry.gl_area, next);
        return true;
    }
    false
}

fn apply_mouse_cursor_update(identity: SurfaceIdentity, update: MouseCursorUpdate) {
    SURFACE_MAP.with(|map| {
        let map = map.borrow();
        let Some(entry) = map.get(&identity.surface_key) else {
            return;
        };
        if entry.identity != identity {
            return;
        }
        apply_mouse_cursor_state(entry, update);
    });
}

fn dispatch_mouse_cursor_update(surface_key: usize, update: MouseCursorUpdate) {
    if glib::MainContext::default().is_owner() {
        SURFACE_MAP.with(|map| {
            if let Some(entry) = map.borrow().get(&surface_key) {
                apply_mouse_cursor_state(entry, update);
            }
        });
        return;
    }

    let Some(identity) = current_surface_identity(surface_key) else {
        return;
    };

    // Capture copied payload and surface generation. GTK access happens
    // later, only if this pointer still identifies the same surface.
    glib::idle_add_once(move || apply_mouse_cursor_update(identity, update));
}

pub fn sync_color_scheme(dark: bool) {
    let scheme = ghostty_color_scheme_for_dark_mode(dark);
    CURRENT_COLOR_SCHEME.store(scheme, Ordering::Relaxed);
    let app = ghostty_app();

    unsafe {
        ghostty_app_set_color_scheme(app, scheme);
    }

    SURFACE_MAP.with(|map| {
        for surface_key in map.borrow().keys() {
            let surface = *surface_key as ghostty_surface_t;
            unsafe {
                ghostty_surface_set_color_scheme(surface, scheme);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Runtime callbacks (C ABI)
// ---------------------------------------------------------------------------

unsafe extern "C" fn ghostty_wakeup_cb(_userdata: *mut c_void) {
    GHOSTTY_WAKEUP.queue(&glib::MainContext::default(), || {
        let app = ghostty_app();
        unsafe { ghostty_app_tick(app) };
    });
}

fn tail_lines_bytes(bytes: &[u8], max_lines: usize) -> &[u8] {
    if max_lines == 0 || bytes.is_empty() {
        return &[];
    }
    let trimmed = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut seen_newlines = 0usize;
    for (idx, &byte) in trimmed.iter().enumerate().rev() {
        if byte == b'\n' {
            seen_newlines += 1;
            if seen_newlines == max_lines {
                return &bytes[idx + 1..];
            }
        }
    }
    bytes
}

fn bounded_scrollback_tail_bytes(bytes: &[u8], top_y: u32, max_lines: usize) -> Option<&[u8]> {
    if max_lines == 0 {
        return Some(&[]);
    }
    if top_y == 0 {
        return Some(tail_lines_bytes(bytes, max_lines));
    }
    // When `top_y > 0`, row `top_y` may land in the middle of a soft-wrapped
    // logical line. Everything strictly after the first newline begins on a
    // true logical line boundary, so the tail is complete iff that suffix
    // contains at least `max_lines` logical lines.
    let first_nl = bytes.iter().position(|&b| b == b'\n')?;
    let after_first = &bytes[first_nl + 1..];
    if after_first.is_empty() {
        return None;
    }
    let trimmed = after_first.strip_suffix(b"\n").unwrap_or(after_first);
    let logical_lines = trimmed.iter().filter(|&&b| b == b'\n').count() + 1;
    (logical_lines >= max_lines).then(|| tail_lines_bytes(after_first, max_lines))
}

fn read_bounded_scrollback_tail(surface: ghostty_surface_t, max_lines: usize) -> Option<String> {
    let mut scrollbar = ghostty_surface_scrollbar_s::default();
    if !unsafe { ghostty_surface_scrollbar(surface, &mut scrollbar) } {
        return None;
    }
    if scrollbar.total == 0 {
        return Some(String::new());
    }
    let total = usize::try_from(scrollbar.total).ok()?;
    let bottom_y = u32::try_from(scrollbar.total - 1).ok()?;
    let cols = usize::from(unsafe { ghostty_surface_size(surface) }.columns).max(80);
    // Start with a 2x physical-row margin to cover typical wrapped lines in a
    // single FFI call, then double if heavily wrapped lines need more rows.
    let mut window_rows = max_lines.saturating_mul(2).max(64).min(total);
    loop {
        let top_y = u32::try_from(total.saturating_sub(window_rows)).ok()?;
        let max_bytes = window_rows
            .saturating_mul(cols)
            .saturating_mul(4)
            .clamp(64 * 1024, 16 * 1024 * 1024);
        let mut text = empty_ghostty_text();
        let ok = unsafe {
            ghostty_surface_read_screen_clipboard_text(
                surface, top_y, bottom_y, max_bytes, &mut text,
            )
        };
        if !ok {
            return None;
        }
        if text.text.is_null() {
            return Some(String::new());
        }
        let bytes = unsafe { std::slice::from_raw_parts(text.text.cast::<u8>(), text.text_len) };
        let resolved = bounded_scrollback_tail_bytes(bytes, top_y, max_lines)
            .map(|slice| String::from_utf8_lossy(slice).into_owned());
        unsafe { ghostty_surface_free_text(surface, &mut text) };
        if let Some(output) = resolved {
            return Some(output);
        }
        if top_y == 0 || window_rows >= total {
            return None;
        }
        window_rows = window_rows.saturating_mul(2).min(total);
    }
}

fn cancel_scrollbar_flush_timer(entry: &SurfaceEntry) {
    if let Some(source_id) = entry.scrollbar_flush_timer.borrow_mut().take() {
        source_id.remove();
    }
}

fn apply_scrollbar_metrics(entry: &SurfaceEntry, metrics: ScrollbarMetrics) {
    cancel_scrollbar_flush_timer(entry);
    entry.scrollbar_syncing.set(true);
    entry.scrollbar_adjustment.configure(
        metrics.offset as f64,
        0.0,
        metrics.total as f64,
        1.0,
        metrics.len as f64,
        metrics.len as f64,
    );
    entry.scrollbar_syncing.set(false);
    entry.scrollbar_applied.set(Some(metrics));
    entry.scrollbar_dirty.set(false);
    if entry.scrollbar.get_visible() != metrics.visible {
        entry.scrollbar.set_visible(metrics.visible);
    }
}

fn should_update_scrollbar_metrics(
    cache: &Cell<Option<ScrollbarMetrics>>,
    next: ScrollbarMetrics,
) -> bool {
    if cache.get() == Some(next) {
        return false;
    }
    cache.set(Some(next));
    true
}

fn should_coalesce_scrollbar_update(
    applied: Option<ScrollbarMetrics>,
    next: ScrollbarMetrics,
) -> bool {
    let Some(prev) = applied else {
        return false;
    };
    prev.visible == next.visible
        && prev.len == next.len
        && prev.is_at_bottom()
        && next.is_at_bottom()
}

fn flush_pending_scrollbar(surface_key: usize) {
    SURFACE_MAP.with(|map| {
        if let Some(entry) = map.borrow().get(&surface_key) {
            entry.scrollbar_flush_timer.borrow_mut().take();
            if entry.gl_area.is_mapped() && entry.scrollbar_dirty.replace(false) {
                if let Some(metrics) = entry.scrollbar_state.get() {
                    apply_scrollbar_metrics(entry, metrics);
                }
            }
        }
    });
}

fn link_popover_anchor_point(x: f64, y: f64) -> (i32, i32) {
    (
        x as i32,
        (y as i32).saturating_sub(LINK_PREVIEW_CURSOR_Y_GAP),
    )
}

fn update_link_popover_anchor(
    popover: &gtk::Popover,
    last_point: &Cell<Option<(i32, i32)>>,
    x: f64,
    y: f64,
) -> bool {
    let point = link_popover_anchor_point(x, y);
    if last_point.get() == Some(point) {
        return false;
    }
    last_point.set(Some(point));
    popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(point.0, point.1, 1, 1)));
    true
}

fn should_send_pointer_leave(state: gtk::gdk::ModifierType) -> bool {
    !state.intersects(
        gtk::gdk::ModifierType::BUTTON1_MASK
            | gtk::gdk::ModifierType::BUTTON2_MASK
            | gtk::gdk::ModifierType::BUTTON3_MASK,
    )
}

#[derive(Default)]
struct MotionCoalescer {
    pending: Cell<Option<(f64, f64, c_int)>>,
    last_sent: Cell<Option<(f64, f64, c_int)>>,
    tick_id: RefCell<Option<gtk::TickCallbackId>>,
}

impl MotionCoalescer {
    fn queue(&self, x: f64, y: f64, mods: c_int, scale_factor: f64) -> bool {
        let scale = scale_factor.max(1.0);
        if self.pending.get().is_none() {
            if let Some((lx, ly, lmods)) = self.last_sent.get() {
                if mods == lmods && (x - lx).abs() * scale < 1.0 && (y - ly).abs() * scale < 1.0 {
                    return false;
                }
            }
        }
        self.pending.set(Some((x, y, mods)));
        true
    }

    fn flush_to_surface(&self, surface: ghostty_surface_t) -> bool {
        let Some((x, y, mods)) = self.pending.take() else {
            return false;
        };
        self.record_sent(x, y, mods);
        unsafe { ghostty_surface_mouse_pos(surface, x, y, mods) };
        true
    }

    fn record_sent(&self, x: f64, y: f64, mods: c_int) {
        self.pending.set(None);
        self.last_sent.set(Some((x, y, mods)));
    }

    fn clear(&self) {
        self.pending.set(None);
        self.last_sent.set(None);
    }

    fn cancel_and_clear(&self) {
        if let Some(tick_id) = self.tick_id.borrow_mut().take() {
            tick_id.remove();
        }
        self.clear();
    }
}
unsafe extern "C" fn ghostty_action_cb(
    app: ghostty_app_t,
    target: ghostty_target_s,
    action: ghostty_action_s,
) -> bool {
    let tag = action.tag;

    match tag {
        GHOSTTY_ACTION_SCROLLBAR => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let scrollbar = unsafe { action.action.scrollbar };
                let next = ScrollbarMetrics {
                    total: scrollbar.total,
                    offset: scrollbar.offset,
                    len: scrollbar.len,
                    visible: CURRENT_SCROLLBAR_ENABLED.load(Ordering::Relaxed)
                        && scrollbar.total > scrollbar.len,
                };
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&surface_key) {
                        if !should_update_scrollbar_metrics(&entry.scrollbar_state, next) {
                            return;
                        }
                        if !entry.gl_area.is_mapped() {
                            entry.scrollbar_dirty.set(true);
                            return;
                        }
                        if should_coalesce_scrollbar_update(entry.scrollbar_applied.get(), next) {
                            entry.scrollbar_dirty.set(true);
                            if entry.scrollbar_flush_timer.borrow().is_none() {
                                let source_id = glib::timeout_add_local_once(
                                    SCROLLBAR_STREAM_COALESCE_INTERVAL,
                                    move || flush_pending_scrollbar(surface_key),
                                );
                                *entry.scrollbar_flush_timer.borrow_mut() = Some(source_id);
                            }
                            return;
                        }
                        apply_scrollbar_metrics(entry, next);
                    }
                });
            }
            true
        }
        GHOSTTY_ACTION_RENDER => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&surface_key) {
                        if entry.gl_area.is_mapped() {
                            entry.gl_area.queue_render();
                        }
                    }
                });
            }
            true
        }
        GHOSTTY_ACTION_SET_TITLE => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let title_ptr = unsafe { action.action.set_title.title };
                if !title_ptr.is_null() {
                    let title = unsafe { std::ffi::CStr::from_ptr(title_ptr) }
                        .to_str()
                        .unwrap_or("")
                        .to_string();
                    SURFACE_MAP.with(|map| {
                        if let Some(entry) = map.borrow().get(&surface_key) {
                            if let Some(cb) = &entry.on_title_changed {
                                cb(&title);
                            }
                        }
                    });
                }
            }
            true
        }
        GHOSTTY_ACTION_DESKTOP_NOTIFICATION => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let title_ptr = unsafe { action.action.desktop_notification.title };
                let body_ptr = unsafe { action.action.desktop_notification.body };
                let title = if title_ptr.is_null() {
                    String::new()
                } else {
                    notification_text(unsafe { std::ffi::CStr::from_ptr(title_ptr) }.to_bytes())
                };
                let body = if body_ptr.is_null() {
                    String::new()
                } else {
                    notification_text(unsafe { std::ffi::CStr::from_ptr(body_ptr) }.to_bytes())
                };
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&surface_key) {
                        if let Some(cb) = &entry.on_desktop_notification {
                            cb(&title, &body, entry.gl_area.is_focus());
                        }
                    }
                });
            }
            true
        }
        GHOSTTY_ACTION_PWD => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let pwd_ptr = unsafe { action.action.pwd.pwd };
                if !pwd_ptr.is_null() {
                    let pwd = unsafe { std::ffi::CStr::from_ptr(pwd_ptr) };
                    if let Some(pwd) = reported_pwd(pwd.to_bytes()) {
                        SURFACE_MAP.with(|map| {
                            if let Some(entry) = map.borrow().get(&surface_key) {
                                if let Some(cb) = &entry.on_pwd_changed {
                                    cb(pwd);
                                }
                            }
                        });
                    }
                }
            }
            true
        }
        GHOSTTY_ACTION_MOUSE_SHAPE => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let shape = unsafe { action.action.mouse_shape };
                dispatch_mouse_cursor_update(surface_key, MouseCursorUpdate::Shape(shape));
            }
            true
        }
        GHOSTTY_ACTION_MOUSE_VISIBILITY => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let visibility = unsafe { action.action.mouse_visibility };
                dispatch_mouse_cursor_update(
                    surface_key,
                    MouseCursorUpdate::Visibility(visibility),
                );
            }
            true
        }
        GHOSTTY_ACTION_MOUSE_OVER_LINK => {
            // Ghostty emits this when the cursor enters / leaves a hyperlink
            // region (only while the link is in its "clickable" state — i.e.
            // Ctrl held). Show the target URL in a libadwaita popover so the
            // user can see where an OSC 8 labelled link actually points
            // before they click — defence against deceptive link-masking.
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let payload = unsafe { action.action.mouse_over_link };
                let raw_bytes = if payload.url.is_null() || payload.len == 0 {
                    None
                } else {
                    Some(unsafe {
                        std::slice::from_raw_parts(payload.url.cast::<u8>(), payload.len)
                    })
                };
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&surface_key) {
                        match raw_bytes {
                            Some(bytes) if widget_has_native_surface(&entry.gl_area) => {
                                let url = String::from_utf8_lossy(bytes);
                                {
                                    let mut last_url = entry.last_link_url.borrow_mut();
                                    if last_url.as_deref() != Some(url.as_ref()) {
                                        entry.link_label.set_text(url.as_ref());
                                        *last_url = Some(url.into_owned());
                                    }
                                }
                                let (x, y) = entry.cursor_pos.get();
                                // GTK default: PositionType::Top centers the
                                // popover horizontally on the rectangle and
                                // anchors its bottom edge to the rectangle's
                                // top edge. The Y-gap keeps the popover clear
                                // of large accessibility cursor skins.
                                update_link_popover_anchor(
                                    &entry.link_popover,
                                    &entry.last_popover_point,
                                    x,
                                    y,
                                );
                                if !entry.link_popover.get_visible() {
                                    entry.link_popover.popup();
                                }
                            }
                            Some(_) | None => {
                                *entry.last_link_url.borrow_mut() = None;
                                entry.last_popover_point.set(None);
                                if entry.link_popover.get_visible() {
                                    entry.link_popover.popdown();
                                }
                            }
                        }
                    }
                });
            }
            true
        }
        GHOSTTY_ACTION_OPEN_URL => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let open_url = unsafe { action.action.open_url };
                if let Some(url) = ghostty_open_url_to_string(open_url) {
                    if let Some(identity) = current_surface_identity(surface_key) {
                        glib::idle_add_local_once(move || {
                            let callback = SURFACE_MAP.with(|map| {
                                let map = map.borrow();
                                map.get(&surface_key)
                                    .filter(|entry| entry.identity == identity)
                                    .and_then(|entry| entry.on_open_url.clone())
                            });
                            if let Some(callback) = callback {
                                callback(&url, LinkOpenRequest::Configured);
                            }
                        });
                    }
                }
            }
            true
        }
        GHOSTTY_ACTION_RING_BELL => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&surface_key) {
                        if let Some(cb) = &entry.on_bell {
                            cb(entry.gl_area.is_focus());
                        }
                    }
                });
            }
            true
        }
        GHOSTTY_ACTION_SHOW_CHILD_EXITED => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let exited = unsafe { action.action.child_exited };
                let exit = ChildExit {
                    code: exited.exit_code,
                    runtime: std::time::Duration::from_millis(exited.runtime_ms),
                };
                let surface_key = unsafe { target.target.surface } as usize;
                let Some(identity) = current_surface_identity(surface_key) else {
                    return true;
                };
                glib::idle_add_local_once(move || {
                    SURFACE_MAP.with(|map| {
                        if let Some(entry) = map
                            .borrow()
                            .get(&surface_key)
                            .filter(|entry| entry.identity == identity)
                        {
                            if entry.hold_config_error {
                                return;
                            }
                            if let Some(cb) = &entry.on_close {
                                if !entry.exit_reported.replace(true) {
                                    cb(Some(exit));
                                }
                            }
                        }
                    });
                });
            }
            true
        }
        GHOSTTY_ACTION_RELOAD_CONFIG => {
            let config = load_ghostty_config();
            if let Some(state) = GHOSTTY.get() {
                state
                    .background_opacity
                    .store(load_background_opacity(config).to_bits(), Ordering::Relaxed);
            }
            CURRENT_SCROLLBAR_ENABLED.store(load_scrollbar_enabled(config), Ordering::Relaxed);
            match target.tag {
                GHOSTTY_TARGET_APP => unsafe {
                    ghostty_app_update_config(app, config);
                },
                GHOSTTY_TARGET_SURFACE => {
                    let surface = unsafe { target.target.surface };
                    unsafe {
                        ghostty_surface_update_config(surface, config);
                    }
                }
                _ => {}
            }
            unsafe {
                ghostty_config_free(config);
            }
            true
        }
        _ => false,
    }
}

/// Ghostty cuts notification fields at a byte count, which can split the last
/// character. Drop that partial character, not the whole field.
fn notification_text(bytes: &[u8]) -> String {
    let complete = match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => &bytes[..error.valid_up_to()],
        _ => bytes,
    };
    String::from_utf8_lossy(complete).into_owned()
}

/// Ghostty reports an empty path when a program resets the directory. Limux
/// keeps the last known directory then, and for a path it cannot save.
fn reported_pwd(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|pwd| !pwd.is_empty())
}

fn ghostty_open_url_to_string(open_url: ghostty_action_open_url_s) -> Option<String> {
    if open_url.url.is_null() || open_url.len == 0 {
        return None;
    }

    let bytes = unsafe { std::slice::from_raw_parts(open_url.url.cast::<u8>(), open_url.len) };
    Some(String::from_utf8_lossy(bytes).to_string())
}

unsafe fn clipboard_surface_from_userdata(userdata: *mut c_void) -> Option<ghostty_surface_t> {
    if userdata.is_null() {
        return None;
    }
    let context = unsafe { &*(userdata as *const ClipboardContext) };
    let surface = context.surface.get();
    if surface.is_null() {
        None
    } else {
        Some(surface)
    }
}

unsafe fn clipboard_context_from_userdata(
    userdata: *mut c_void,
) -> Option<&'static ClipboardContext> {
    if userdata.is_null() {
        return None;
    }
    Some(unsafe { &*(userdata as *const ClipboardContext) })
}

fn clipboard_read_text_cstring(text: Option<&str>) -> CString {
    CString::new(text.unwrap_or_default().replace('\0', ""))
        .expect("clipboard text should not contain NUL bytes")
}

fn clipboard_completion_text_ptr(text: *const c_char) -> *const c_char {
    if text.is_null() {
        EMPTY_CLIPBOARD_TEXT.as_ptr().cast()
    } else {
        text
    }
}

fn clipboard_from_type(display: &gtk::gdk::Display, clipboard_type: c_int) -> gtk::gdk::Clipboard {
    if matches!(
        clipboard_type,
        GHOSTTY_CLIPBOARD_SELECTION | GHOSTTY_CLIPBOARD_PRIMARY
    ) {
        display.primary_clipboard()
    } else {
        display.clipboard()
    }
}

fn clipboard_has_text(clipboard: &gtk::gdk::Clipboard) -> bool {
    let formats = clipboard.formats();
    let mime_types = formats.mime_types();
    if clipboard_formats_include_image(mime_types.iter().map(|mime| mime.as_str())) {
        return false;
    }

    clipboard_formats_include_text(
        formats.contains_type(String::static_type()),
        mime_types.iter().map(|mime| mime.as_str()),
    )
}

fn clipboard_formats_include_image<'a>(mime_types: impl IntoIterator<Item = &'a str>) -> bool {
    mime_types
        .into_iter()
        .any(|mime| mime.starts_with("image/"))
}

fn clipboard_formats_include_text<'a>(
    has_string_type: bool,
    mime_types: impl IntoIterator<Item = &'a str>,
) -> bool {
    if !has_string_type {
        return false;
    }

    mime_types.into_iter().any(|mime| {
        mime.eq_ignore_ascii_case("text/plain")
            || mime.eq_ignore_ascii_case("text/plain;charset=utf-8")
    })
}

fn clipboard_write_policy(
    clipboard_type: c_int,
    copy_selection_to_clipboard: bool,
) -> ClipboardWritePolicy {
    if clipboard_type == GHOSTTY_CLIPBOARD_SELECTION {
        ClipboardWritePolicy {
            write_clipboard: copy_selection_to_clipboard,
            write_primary: true,
            show_toast: copy_selection_to_clipboard,
        }
    } else if clipboard_type == GHOSTTY_CLIPBOARD_PRIMARY {
        // A program asked for the primary selection alone.
        ClipboardWritePolicy {
            write_clipboard: false,
            write_primary: true,
            show_toast: false,
        }
    } else {
        ClipboardWritePolicy {
            write_clipboard: true,
            write_primary: true,
            show_toast: true,
        }
    }
}

unsafe extern "C" fn ghostty_close_surface_cb(userdata: *mut c_void, _process_alive: bool) {
    let Some(surface_key) =
        (unsafe { clipboard_surface_from_userdata(userdata) }).map(|surface| surface as usize)
    else {
        return;
    };
    let Some(identity) = current_surface_identity(surface_key) else {
        return;
    };
    glib::idle_add_local_once(move || {
        SURFACE_MAP.with(|map| {
            if let Some(entry) = map
                .borrow()
                .get(&surface_key)
                .filter(|entry| entry.identity == identity)
            {
                if let Some(cb) = &entry.on_close {
                    if !entry.exit_reported.replace(true) {
                        cb(None);
                    }
                }
            }
        });
    });
}

// ---------------------------------------------------------------------------
// Surface creation
// ---------------------------------------------------------------------------

/// A terminal's child process ending, as Ghostty reports it. `runtime` is how
/// long the process itself ran, which a late surface start does not stretch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChildExit {
    pub code: u32,
    pub runtime: std::time::Duration,
}

pub struct TerminalCallbacks {
    pub on_output_activity: Rc<dyn Fn(Instant)>,
    pub on_title_changed: Box<TitleChangedCallback>,
    pub on_pwd_changed: Box<PwdChangedCallback>,
    pub on_desktop_notification: Box<DesktopNotificationCallback>,
    pub on_bell: Box<BellCallback>,
    pub on_close: Box<dyn Fn(Option<ChildExit>)>,
    pub on_open_url: Box<OpenUrlCallback>,
    pub on_open_browser_here: Box<VoidCallback>,
    pub on_split_right: Box<VoidCallback>,
    pub on_split_down: Box<VoidCallback>,
    pub on_open_keybinds: Box<WidgetCallback>,
    /// Whether the context menu offers what only a workspace pane can do:
    /// IDs, Browser, splits, Keybinds and opening links in a browser tab.
    pub in_workspace: bool,
    pub identity: Box<IdentityCallback>,
    /// `Err` means the originating tab no longer exists. That must not become a
    /// local save. Terminals that were never pane tabs are local.
    pub image_paste_destination: Box<dyn Fn() -> Result<image_paste::ImagePasteDestination, ()>>,
    pub hover_focus: Box<dyn Fn() -> bool>,
    pub copy_selection_to_clipboard: Box<dyn Fn() -> bool>,
}

impl TerminalCallbacks {
    pub(crate) fn disconnected() -> Self {
        Self {
            on_output_activity: Rc::new(|_| {}),
            image_paste_destination: Box::new(|| Ok(image_paste::ImagePasteDestination::Local)),
            on_title_changed: Box::new(|_| {}),
            on_pwd_changed: Box::new(|_| {}),
            on_desktop_notification: Box::new(|_, _, _| {}),
            on_bell: Box::new(|_| {}),
            on_close: Box::new(|_| {}),
            on_open_url: Box::new(|_, _| {}),
            on_open_browser_here: Box::new(|| {}),
            on_split_right: Box::new(|| {}),
            on_split_down: Box::new(|| {}),
            on_open_keybinds: Box::new(|_| {}),
            in_workspace: true,
            identity: Box::new(|| TerminalIdentity {
                workspace_id: None,
                surface_id: String::new(),
            }),
            hover_focus: Box::new(|| false),
            copy_selection_to_clipboard: Box::new(|| false),
        }
    }
}

#[derive(Default)]
pub struct TerminalOptions {
    pub track_output_activity: bool,
    pub suppress_initial_focus: bool,
    pub saved_font_size: Option<f32>,
    pub startup_command: Option<String>,
    /// Structured command argv executed directly without a shell wrapper
    /// (used for `-e <cmd> [args...]` standalone launches). Takes precedence
    /// over `startup_command`.
    pub startup_argv: Option<Vec<String>>,
    pub initial_input: Option<String>,
    /// Extra environment variables to expose to the spawned shell
    /// (e.g. `LIMUX_WORKSPACE_ID`, `LIMUX_SURFACE_ID`, `LIMUX_PANE_ID`, `LIMUX_SOCKET`).
    ///
    /// These are resolved at pane-creation time so scripts running inside the
    /// terminal can discover their own workspace/surface/pane without having
    /// to call `limux identify` first. This is the foundation for the cmux
    /// agent-to-agent communication workflow.
    pub extra_env: Vec<(String, String)>,
}

/// Resolve effective base font defaults from Ghostty's default files and
/// recursive `config-file` includes (before Limux's terminal-font overlay).
pub(crate) fn base_ghostty_font_defaults() -> crate::ghostty_config::GhosttyFontDefaults {
    if let Some(cached) = BASE_GHOSTTY_FONT_DEFAULTS
        .lock()
        .expect("base ghostty font defaults lock poisoned")
        .as_ref()
    {
        return cached.clone();
    }

    if GHOSTTY.get().is_some() {
        let parsed = unsafe {
            let config = ghostty_config_new();
            if config.is_null() {
                None
            } else {
                ghostty_config_load_default_files(config);
                ghostty_config_load_recursive_files(config);
                let contents = serialized_config(config);
                ghostty_config_free(config);
                contents
                    .map(|c| crate::ghostty_config::GhosttyFontDefaults::from_config_contents(&c))
            }
        };
        if let Some(defaults) = parsed {
            *BASE_GHOSTTY_FONT_DEFAULTS
                .lock()
                .expect("base ghostty font defaults lock poisoned") = Some(defaults.clone());
            return defaults;
        }
    }

    crate::ghostty_config::read_font_defaults()
}

/// Default font-size from Ghostty's resolved base configuration.
pub(crate) fn default_font_size() -> f32 {
    if let Some(cached) = BASE_GHOSTTY_FONT_DEFAULTS
        .lock()
        .expect("base ghostty font defaults lock poisoned")
        .as_ref()
    {
        return cached.size;
    }
    if GHOSTTY.get().is_some() {
        return base_ghostty_font_defaults().size;
    }
    crate::ghostty_config::read_font_size()
}

fn free_terminal_surface(
    surface: ghostty_surface_t,
    clipboard_context_cell: &Cell<*mut ClipboardContext>,
    gl_area: &gtk::GLArea,
) {
    let surface_key = surface as usize;
    let entry = SURFACE_MAP.with(|map| map.borrow_mut().remove(&surface_key));
    let clipboard_context = entry
        .as_ref()
        .map(|entry| entry.clipboard_context)
        .unwrap_or_else(|| clipboard_context_cell.get());

    clipboard_context_cell.set(ptr::null_mut());
    if let Some(entry) = entry.as_ref() {
        cancel_scrollbar_flush_timer(entry);
        entry.link_popover.popdown();
        unregister_surface_identity(entry.identity);
    }

    image_paste::cancel_surface(surface_key);
    clipboard::cancel_surface_requests(surface_key);

    // The Linux C API frees GL objects in the caller's current context. A
    // shell exit runs from an idle callback, where another terminal's context
    // (or none) may be current. Bind this terminal before freeing its renderer.
    // An unrealized surface already released its GL resources in unrealize.
    if gl_area.is_realized() {
        gl_area.make_current();
    }

    // Ghostty can invoke callbacks while its worker threads stop. Keep callback
    // userdata and widgets alive until deinitialization finishes.
    unsafe { ghostty_surface_free(surface) };
    if !clipboard_context.is_null() {
        unsafe {
            drop(Box::from_raw(clipboard_context));
        }
    }
    drop(entry);
}

/// Wait for one compositor frame after running `hide`, then run `detach`.
///
/// Unrealizing a GLArea whose last frame the renderer still holds makes GTK
/// copy that frame back to the CPU (`gdk_gl_texture_release`). On NVIDIA the
/// copy can segfault inside the driver, and when GTK shares the frame as a
/// dmabuf it also leaks the copy. After one frame without the widget,
/// unrealize just deletes the textures. An unrealized widget is in no frame
/// and is detached at once without calling `hide`. An unmapped one still waits:
/// the last frame may show it from before an ancestor was hidden or its
/// workspace switched away.
pub(crate) fn run_after_repaint(
    anchor: &gtk::Widget,
    hide: impl FnOnce(),
    detach: impl FnOnce() + 'static,
) {
    let Some(clock) = anchor.frame_clock() else {
        detach();
        return;
    };
    hide();

    let detach = Rc::new(RefCell::new(Some(detach)));
    let handler: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::default();
    let timeout: Rc<RefCell<Option<glib::SourceId>>> = Rc::default();
    let finish = {
        let clock = clock.clone();
        let handler = handler.clone();
        let timeout = timeout.clone();
        move || {
            let id = handler.borrow_mut().take();
            if let Some(id) = id {
                // Closing the window can dispose its clock before the fallback.
                if unsafe {
                    glib::gobject_ffi::g_signal_handler_is_connected(
                        clock.as_ptr().cast(),
                        id.as_raw(),
                    ) != 0
                } {
                    clock.disconnect(id);
                }
            }
            let source = timeout.borrow_mut().take();
            if let Some(source) = source {
                source.remove();
            }
            let detach = detach.borrow_mut().take();
            if let Some(detach) = detach {
                detach();
            }
        }
    };
    // A frame already under way may have been painted before the hide.
    let hidden_at = clock.frame_counter();
    let on_paint = finish.clone();
    let id = clock.connect_after_paint(move |clock| {
        if clock.frame_counter() > hidden_at {
            on_paint();
        }
    });
    *handler.borrow_mut() = Some(id);
    // Hiding an unmapped widget queues no frame of its own.
    clock.request_phase(gtk::gdk::FrameClockPhase::AFTER_PAINT);
    // A minimized window stops painting after at most one more frame. Below
    // the redraw priority: when a busy main loop makes both due at once, the
    // pending paint goes first.
    let source =
        glib::timeout_add_local_full(Duration::from_millis(100), glib::Priority::DEFAULT_IDLE, {
            let timeout = timeout.clone();
            move || {
                // Firing: the source ends on its own, nothing is left to remove.
                timeout.borrow_mut().take();
                finish();
                glib::ControlFlow::Break
            }
        });
    *timeout.borrow_mut() = Some(source);
}

/// Hide `widget`, then run `detach` once its window has painted a frame
/// without it (see [`run_after_repaint`]).
pub(crate) fn detach_after_repaint(widget: &gtk::Widget, detach: impl FnOnce() + 'static) {
    let widget_for_hide = widget.clone();
    run_after_repaint(
        widget,
        move || {
            unset_focus_within(&widget_for_hide);
            widget_for_hide.set_visible(false);
        },
        detach,
    );
}

/// Unset the window's focus when it is inside `widget`, before `widget` is
/// hidden or unparented.
///
/// Hiding or unparenting the focus, or an ancestor of it, makes GTK keep that
/// widget to move the focus from at the next frame. GTK 4.22 overwrites the
/// ref when another such call lands first, so the widget and its whole tree
/// leak (fixed on GTK main by a6e1c8a5). Teardowns chain them: hiding a
/// stack's visible child makes the stack drop it too, closing a pane hides
/// the old split tree and then the pane, a popover hides and then unparents.
/// Where the focus should go next is up to the caller (the next tab, the pane
/// or workspace that takes the place).
pub(crate) fn unset_focus_within(widget: &gtk::Widget) {
    if focus_is_within(widget) {
        if let Some(root) = widget.root() {
            root.set_focus(None::<&gtk::Widget>);
        }
    }
}

pub(crate) fn focus_is_within(widget: &gtk::Widget) -> bool {
    widget
        .root()
        .and_then(|root| root.focus())
        .is_some_and(|focus| &focus == widget || focus.is_ancestor(widget))
}

/// Remove `widget` from its `gtk::Stack` once its window has painted a frame
/// without it (see [`detach_after_repaint`]).
pub(crate) fn remove_from_stack_after_repaint(widget: &gtk::Widget) {
    let child = widget.clone();
    detach_after_repaint(widget, move || remove_from_stack(&child));
}

/// Remove `widget` from the `gtk::Stack` it is in, if any. The stack is looked
/// up when this runs: a tab moved between panes changes stacks meanwhile.
pub(crate) fn remove_from_stack(widget: &gtk::Widget) {
    if let Some(stack) = widget
        .parent()
        .and_then(|parent| parent.downcast::<gtk::Stack>().ok())
    {
        stack.remove(widget);
    }
}

/// Create a new Ghostty-powered terminal widget.
/// Returns an Overlay (GLArea + toast layer) for embedding in the pane.
pub fn create_terminal(
    working_directory: Option<&str>,
    options: TerminalOptions,
    callbacks: TerminalCallbacks,
) -> TerminalWidget {
    let gl_area = gtk::GLArea::new();
    gl_area.set_hexpand(true);
    gl_area.set_vexpand(true);
    // auto_render=true ensures GTK continuously redraws the GLArea,
    // which forces its internal FBO to match the current allocation.
    // With auto_render=false, the FBO may stay at the initial size.
    gl_area.set_auto_render(true);
    gl_area.set_focusable(true);
    gl_area.set_can_focus(true);
    set_gtk_mouse_cursor(&gl_area, MouseCursorState::default());
    let wd = working_directory.map(|s| s.to_string());
    let output_activity_enabled = Rc::new(Cell::new(options.track_output_activity));
    let saved_font_size = options.saved_font_size;
    let suppress_initial_focus = options.suppress_initial_focus;
    let startup_command = options.startup_command;
    let startup_argv = options.startup_argv;
    let initial_input = options.initial_input;
    let extra_env = options.extra_env;
    let callbacks = Rc::new(RefCell::new(callbacks));
    let surface_cell: Rc<RefCell<Option<ghostty_surface_t>>> = Rc::new(RefCell::new(None));
    let display_realized: Rc<DisplayRealizeState> = Rc::new(DisplayRealizeState::default());
    let shutting_down = Rc::new(Cell::new(false));
    let background_realize = Rc::new(BackgroundRealizeState {
        suppress_focus: Cell::new(suppress_initial_focus),
        ..Default::default()
    });
    let had_focus = Rc::new(Cell::new(false));
    let scrollbar_syncing = Rc::new(Cell::new(false));
    let clipboard_context_cell: Rc<Cell<*mut ClipboardContext>> =
        Rc::new(Cell::new(ptr::null_mut()));
    let cursor_pos: Rc<Cell<(f64, f64)>> = Rc::new(Cell::new((0.0, 0.0)));
    let last_popover_point: Rc<Cell<Option<(i32, i32)>>> = Rc::new(Cell::new(None));
    let motion_coalescer = Rc::new(MotionCoalescer::default());
    let signal_handlers = Rc::new(RefCell::new(Vec::new()));
    let controllers = Rc::new(RefCell::new(Vec::new()));

    // Popover used by the OSC 8 hover preview. Built via the same helpers
    // as the right-click context menu so the look matches by construction.
    let link_label = gtk::Label::new(None);
    link_label.set_selectable(false);
    let link_inner = build_popover_inner_box();
    link_inner.append(&link_label);
    let link_popover = build_floating_popover(&gl_area, &link_inner);
    link_popover.set_autohide(false);
    // Above the cursor by default, web-browser style. GTK auto-flips to
    // Bottom if there isn't enough room above the pointing rectangle.
    link_popover.set_position(gtk::PositionType::Top);
    link_popover.set_can_focus(false);

    // Create overlay early so closures can capture it for toast notifications
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&gl_area));
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);

    let scrollbar_adjustment = gtk::Adjustment::new(0.0, 0.0, 0.0, 1.0, 0.0, 0.0);
    let scrollbar = gtk::Scrollbar::new(gtk::Orientation::Vertical, Some(&scrollbar_adjustment));
    scrollbar.set_visible(false);
    scrollbar.set_vexpand(true);
    // The scrollbar must be an overlay child, not a sibling in the box below.
    // Ghostty emits a SCROLLBAR action whenever `total > len` flips, and we
    // toggle visibility in response. As a Box sibling that consumes layout
    // width, showing/hiding it reallocated the GLArea, changed the terminal
    // grid columns, and reflowed the text left/right — the "window bounces"
    // flicker in issue #136. Overlaid, the terminal keeps its full width and
    // the scrollbar just draws (or stops drawing) on top of it.
    scrollbar.set_halign(gtk::Align::End);
    scrollbar.set_valign(gtk::Align::Fill);
    overlay.add_overlay(&scrollbar);

    let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    root.set_hexpand(true);
    root.set_vexpand(true);
    root.append(&overlay);

    let search_entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .placeholder_text("Find in terminal")
        .build();
    let search_bar = gtk::SearchBar::new();
    search_bar.set_show_close_button(true);
    search_bar.connect_entry(&search_entry);
    search_bar.set_child(Some(&search_entry));
    search_bar.set_valign(gtk::Align::Start);
    search_bar.set_halign(gtk::Align::Fill);
    search_bar.set_margin_top(8);
    search_bar.set_margin_start(8);
    search_bar.set_margin_end(8);
    overlay.add_overlay(&search_bar);

    let pane_ime = Rc::new(crate::ime::create_pane_ime(&surface_cell));
    // Aliases for the focus / lifecycle wiring further down. Cheap
    // GObject clones, not state copies.
    let im_context = pane_ime.primary.clone();
    let im_fallback = pane_ime.fallback.clone();

    let handle = TerminalHandle {
        surface_cell: surface_cell.clone(),
        output_activity_enabled: output_activity_enabled.clone(),
        clipboard_context_cell: clipboard_context_cell.clone(),
        shutting_down: shutting_down.clone(),
        background_realize: background_realize.clone(),
        gl_area: gl_area.clone(),
        link_popover: link_popover.clone(),
        search_bar: search_bar.clone(),
        search_entry: search_entry.clone(),
        callbacks: callbacks.clone(),
        pane_ime: pane_ime.clone(),
        motion_coalescer: motion_coalescer.clone(),
        signal_handlers: signal_handlers.clone(),
        controllers: controllers.clone(),
        driven_at: Rc::default(),
    };

    {
        let background_realize = background_realize.clone();
        let shutting_down = shutting_down.clone();
        let handler = gl_area.connect_root_notify(move |gl_area| {
            if !background_realize.requested.get() || gl_area.root().is_none() {
                return;
            }
            let gl_area = gl_area.downgrade();
            let background_realize = background_realize.clone();
            let shutting_down = shutting_down.clone();
            // Finish rooting first, without waiting for foreground work to idle.
            glib::idle_add_local_full(glib::Priority::DEFAULT, move || {
                if let Some(gl_area) = gl_area.upgrade() {
                    background_realize.realize(&gl_area, &shutting_down);
                }
                glib::ControlFlow::Break
            });
        });
        track_signal(&signal_handlers, &gl_area, handler);
    }

    {
        let surface_cell = surface_cell.clone();
        let handler = gl_area.connect_map(move |gl_area| {
            gl_area.set_auto_render(true);
            if let Some(surface) = *surface_cell.borrow() {
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&(surface as usize)) {
                        entry.output_activity.set_mapped(true);
                        if entry.scrollbar_dirty.replace(false) {
                            if let Some(metrics) = entry.scrollbar_state.get() {
                                apply_scrollbar_metrics(entry, metrics);
                            }
                        }
                    }
                });
                unsafe {
                    ghostty_surface_set_occlusion(surface, true);
                    ghostty_surface_set_focus(surface, gl_area.is_focus());
                }
                refresh_surface_display(surface, gl_area);
            } else {
                gl_area.queue_render();
            }
        });
        track_signal(&signal_handlers, &gl_area, handler);
    }

    {
        let surface_cell = surface_cell.clone();
        let motion_for_unmap = motion_coalescer.clone();
        let handler = gl_area.connect_unmap(move |gl_area| {
            motion_for_unmap.cancel_and_clear();
            gl_area.set_auto_render(false);
            if let Some(surface) = *surface_cell.borrow() {
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&(surface as usize)) {
                        cancel_scrollbar_flush_timer(entry);
                        entry.output_activity.set_mapped(false);
                    }
                });
                unsafe {
                    ghostty_surface_set_occlusion(surface, false);
                    ghostty_surface_set_focus(surface, false);
                }
            }
        });
        track_signal(&signal_handlers, &gl_area, handler);
    }

    {
        let surface_cell = surface_cell.clone();
        let handler = search_entry.connect_search_changed(move |entry| {
            surface_action(
                *surface_cell.borrow(),
                &terminal_search_action(entry.text().as_str()),
            );
        });
        track_signal(&signal_handlers, &search_entry, handler);
    }
    {
        let surface_cell = surface_cell.clone();
        let gl_area = gl_area.downgrade();
        // GTK itself hides the bar on Escape and on its close button. The hidden
        // entry keeps the focus, and takes what is typed, until its animation
        // ends, so give the focus back as soon as the mode changes.
        let handler = search_bar.connect_search_mode_enabled_notify(move |search_bar| {
            if search_bar.is_search_mode() {
                return;
            }
            surface_action(*surface_cell.borrow(), "end_search");
            if let Some(gl_area) = gl_area.upgrade() {
                gl_area.grab_focus();
            }
        });
        track_signal(&signal_handlers, &search_bar, handler);
    }
    {
        let surface_cell = surface_cell.clone();
        let scrollbar_syncing = scrollbar_syncing.clone();
        let handler = scrollbar_adjustment.connect_value_changed(move |adj| {
            if scrollbar_syncing.get() {
                return;
            }

            let surface = *surface_cell.borrow();
            if let Some(surface) = surface {
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&(surface as usize)) {
                        cancel_scrollbar_flush_timer(entry);
                        entry.scrollbar_state.set(None);
                        entry.scrollbar_applied.set(None);
                    }
                });
            }
            let row = adj.value().round() as usize;
            surface_action(surface, &format!("scroll_to_row:{row}"));
        });
        track_signal(&signal_handlers, &scrollbar_adjustment, handler);
    }

    // On realize: create the Ghostty surface
    {
        let gl = gl_area.clone();
        let overlay_for_map = overlay.clone();
        let scrollbar_for_map = scrollbar.clone();
        let scrollbar_adjustment_for_map = scrollbar_adjustment.clone();
        let link_popover_for_map = link_popover.clone();
        let link_label_for_map = link_label.clone();
        let last_popover_point_for_map = last_popover_point.clone();
        let cursor_pos_for_map = cursor_pos.clone();
        let surface_cell = surface_cell.clone();
        let callbacks = callbacks.clone();
        let had_focus = had_focus.clone();
        let clipboard_context_cell = clipboard_context_cell.clone();
        let scrollbar_syncing = scrollbar_syncing.clone();
        let extra_env = extra_env.clone();
        let shutting_down = shutting_down.clone();
        let display_realized = display_realized.clone();
        let pane_ime = pane_ime.clone();
        let output_activity_enabled = output_activity_enabled.clone();
        let background_realize = background_realize.clone();
        let handler = gl_area.connect_realize(move |gl_area| {
            if shutting_down.get() {
                return;
            }
            pane_ime.attach(gl_area);
            gl_area.make_current();
            if let Some(err) = gl_area.error() {
                eprintln!("limux: GLArea error after make_current: {err}");
                return;
            }

            // If the surface already exists (reparenting from a split),
            // reinitialize the GL renderer with the new GL context while
            // preserving the terminal/pty state.
            if let Some(surface) = *surface_cell.borrow() {
                refresh_realized_surface_display(surface, gl_area, &display_realized);
                let gl_area = gl_area.clone();
                glib::idle_add_local_once(move || {
                    gl_area.queue_render();
                });
                return;
            }

            let app = ghostty_app();
            let mut config = unsafe { ghostty_surface_config_new() };
            let is_mapped = gl_area.is_mapped();
            let output_activity =
                output_activity::OutputActivity::new(output_activity_enabled.get(), is_mapped);
            config.pty_tee_cb = Some(output_activity::pty_output_cb);
            config.pty_tee_userdata = std::sync::Arc::as_ptr(&output_activity).cast_mut().cast();
            let clipboard_context = Box::into_raw(Box::new(ClipboardContext {
                surface: Cell::new(ptr::null_mut()),
                callbacks: callbacks.clone(),
                url_probe: RefCell::new(None),
                url_probe_active: Cell::new(false),
            }));
            config.platform_tag = GHOSTTY_PLATFORM_LINUX;
            config.platform = ghostty_platform_u {
                linux_platform: ghostty_platform_linux_s {
                    reserved: ptr::null_mut(),
                },
            };
            config.userdata = clipboard_context.cast();

            let scale = gl_area.scale_factor() as f64;
            config.scale_factor = scale;
            config.context = GHOSTTY_SURFACE_CONTEXT_WINDOW;

            let c_wd = wd.as_ref().and_then(|s| CString::new(s.as_str()).ok());
            if let Some(ref cwd) = c_wd {
                config.working_directory = cwd.as_ptr();
            }

            // Build env_vars array for the spawned shell. Keep the CStrings
            // and the ghostty_env_var_s array alive until after
            // ghostty_surface_new returns — Ghostty dupes the strings into
            // its own arena (see ghostty/src/apprt/embedded.zig:573), so we
            // only need the pointers valid across that single call.
            let mut env_cstrings: Vec<(CString, CString)> = Vec::with_capacity(extra_env.len());
            for (k, v) in extra_env.iter() {
                if let (Ok(k_c), Ok(v_c)) = (CString::new(k.as_str()), CString::new(v.as_str())) {
                    env_cstrings.push((k_c, v_c));
                }
            }
            let mut env_vars_raw: Vec<ghostty_env_var_s> = env_cstrings
                .iter()
                .map(|(k, v)| ghostty_env_var_s {
                    key: k.as_ptr(),
                    value: v.as_ptr(),
                })
                .collect();
            if !env_vars_raw.is_empty() {
                config.env_vars = env_vars_raw.as_mut_ptr();
                config.env_var_count = env_vars_raw.len();
            }

            let c_startup_command = startup_command
                .as_ref()
                .and_then(|command| CString::new(command.as_str()).ok());
            if let Some(ref command) = c_startup_command {
                config.command = command.as_ptr();
                eprintln!(
                    "limux: starting restored terminal command={}",
                    command.to_string_lossy()
                );
            }

            let c_initial_input = initial_input
                .as_ref()
                .and_then(|input| CString::new(input.as_str()).ok());
            if let Some(ref input) = c_initial_input {
                config.initial_input = input.as_ptr();
            }

            let hold_config_error = flatpak::enabled() && flatpak::holds_config_error();
            let surface = if flatpak::enabled() {
                config.wait_after_command = flatpak::wait_after_command(startup_command.as_deref());
                match flatpak::argv(
                    startup_command.as_deref(),
                    startup_argv.as_deref(),
                    &extra_env,
                ) {
                    Ok(argv) => {
                        let pointers: Vec<_> = argv.iter().map(|arg| arg.as_ptr()).collect();
                        unsafe {
                            ghostty_surface_new_with_argv(
                                app,
                                &config,
                                pointers.as_ptr(),
                                pointers.len(),
                            )
                        }
                    }
                    Err(error) => {
                        eprintln!("limux: invalid Flatpak terminal command: {error}");
                        ptr::null_mut()
                    }
                }
            } else if let Some(argv) = startup_argv.as_deref().filter(|argv| !argv.is_empty()) {
                match argv
                    .iter()
                    .map(|arg| CString::new(arg.as_str()))
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(c_argv) => {
                        let pointers: Vec<_> = c_argv.iter().map(|arg| arg.as_ptr()).collect();
                        unsafe {
                            ghostty_surface_new_with_argv(
                                app,
                                &config,
                                pointers.as_ptr(),
                                pointers.len(),
                            )
                        }
                    }
                    Err(error) => {
                        eprintln!("limux: invalid terminal command argument: {error}");
                        ptr::null_mut()
                    }
                }
            } else {
                unsafe { ghostty_surface_new(app, &config) }
            };
            if surface.is_null() {
                unsafe {
                    drop(Box::from_raw(clipboard_context));
                }
                eprintln!("limux: failed to create ghostty surface");
                return;
            }
            if flatpak::enabled() {
                flatpak::surface_created();
            }
            let surface_key = surface as usize;
            let surface_identity = register_surface_identity(surface_key);
            output_activity.bind(surface_identity);
            unsafe {
                (*clipboard_context).surface.set(surface);
                ghostty_surface_set_color_scheme(surface, current_ghostty_color_scheme());
            }
            clipboard_context_cell.set(clipboard_context);

            // Apply saved font size (if different from ghostty default)
            if let Some(size) = saved_font_size {
                let action = format!("set_font_size:{size}");
                unsafe {
                    ghostty_surface_binding_action(
                        surface,
                        action.as_ptr() as *const c_char,
                        action.len(),
                    );
                }
            }

            // A restored background terminal may never receive an initial unmap.
            // Keep its renderer paused before sizing so it does not schedule an
            // offscreen draw pass before its first map.
            let is_mapped = gl_area.is_mapped();
            gl_area.set_auto_render(is_mapped);
            unsafe { ghostty_surface_set_occlusion(surface, is_mapped) };

            // Set initial size in physical pixels. GTK allocation is logical
            // CSS pixels; Ghostty's GL renderer expects the backing FBO size.
            let alloc = gl_area.allocation();
            let initial_display_size =
                physical_size_for_allocation(alloc.width(), alloc.height(), gl_area.scale_factor());
            if let Some((width, height, scale_factor)) = initial_display_size {
                let scale = scale_factor as f64;
                unsafe {
                    ghostty_surface_set_content_scale(surface, scale, scale);
                    ghostty_surface_set_size(surface, width, height);
                }
                if is_mapped {
                    unsafe { ghostty_surface_refresh(surface) };
                    gl_area.queue_render();
                }
            }

            SURFACE_MAP.with(|map| {
                map.borrow_mut().insert(
                    surface_key,
                    SurfaceEntry {
                        _startup_command: c_startup_command,
                        identity: surface_identity,
                        output_activity,
                        output_callbacks: callbacks.clone(),
                        gl_area: gl.clone(),
                        toast_overlay: overlay_for_map.clone(),
                        scrollbar: scrollbar_for_map.clone(),
                        scrollbar_adjustment: scrollbar_adjustment_for_map.clone(),
                        scrollbar_syncing: scrollbar_syncing.clone(),
                        scrollbar_state: Cell::new(None),
                        scrollbar_applied: Cell::new(None),
                        scrollbar_dirty: Cell::new(false),
                        scrollbar_flush_timer: RefCell::new(None),
                        on_title_changed: Some(Box::new({
                            let cb = callbacks.clone();
                            move |title| {
                                let callbacks = cb.borrow();
                                (callbacks.on_title_changed)(title);
                            }
                        })),
                        on_pwd_changed: Some(Box::new({
                            let cb = callbacks.clone();
                            move |pwd| {
                                let callbacks = cb.borrow();
                                (callbacks.on_pwd_changed)(pwd);
                            }
                        })),
                        on_desktop_notification: Some(Box::new({
                            let cb = callbacks.clone();
                            move |title, body, source_focused| {
                                let callbacks = cb.borrow();
                                (callbacks.on_desktop_notification)(title, body, source_focused);
                            }
                        })),
                        on_bell: Some(Box::new({
                            let cb = callbacks.clone();
                            move |source_focused| {
                                let callbacks = cb.borrow();
                                (callbacks.on_bell)(source_focused);
                            }
                        })),
                        on_open_url: Some(Rc::new({
                            let cb = callbacks.clone();
                            move |url, destination| {
                                let callbacks = cb.borrow();
                                (callbacks.on_open_url)(url, destination);
                            }
                        })),
                        exit_reported: Cell::new(false),
                        hold_config_error,
                        on_close: Some(Box::new({
                            let cb = callbacks.clone();
                            move |exit| {
                                let callbacks = cb.borrow();
                                (callbacks.on_close)(exit);
                            }
                        })),
                        clipboard_context,
                        link_popover: link_popover_for_map.clone(),
                        link_label: link_label_for_map.clone(),
                        last_link_url: RefCell::new(None),
                        last_popover_point: last_popover_point_for_map.clone(),
                        cursor_pos: cursor_pos_for_map.clone(),
                        mouse_cursor: Cell::new(MouseCursorState::default()),
                        last_display_size: Cell::new(initial_display_size),
                        resize_deferred: Cell::new(false),
                    },
                );
            });

            display_realized.adopt_realized();
            *surface_cell.borrow_mut() = Some(surface);

            let suppress_focus = background_realize.suppress_focus.get();
            unsafe {
                ghostty_surface_set_focus(surface, !suppress_focus || gl_area.has_focus());
            }
            if !suppress_focus {
                request_terminal_focus(gl_area, &had_focus);
            }
        });
        track_signal(&signal_handlers, &gl_area, handler);
    }

    // On render: draw the surface.
    {
        let surface_cell = surface_cell.clone();
        let handler = gl_area.connect_render(move |_gl_area, _context| {
            if let Some(surface) = *surface_cell.borrow() {
                unsafe { ghostty_surface_draw(surface) };
            }
            glib::Propagation::Stop
        });
        track_signal(&signal_handlers, &gl_area, handler);
    }

    // On resize: update Ghostty's terminal grid size and queue a redraw.
    // The actual GL viewport is set by GTK when the render signal fires,
    // so we must NOT call ghostty_surface_draw here — the viewport would
    // still be the old size. Instead we queue_render() and let the render
    // callback draw with the correct viewport.
    {
        let surface_cell = surface_cell.clone();
        let gl_for_resize = gl_area.clone();
        let had_focus = had_focus.clone();
        let pane_ime_resize = pane_ime.clone();
        let handler = gl_area.connect_resize(move |gl_area, width, height| {
            pane_ime_resize.invalidate_cursor_location();
            if let Some(surface) = *surface_cell.borrow() {
                let w = width as u32;
                let h = height as u32;
                if w > 0 && h > 0 {
                    let deferred = layout_animation_active()
                        && SURFACE_MAP.with(|map| {
                            map.borrow()
                                .get(&(surface as usize))
                                .filter(|entry| entry.last_display_size.get().is_some())
                                .map(|entry| {
                                    entry.resize_deferred.set(true);
                                    true
                                })
                                .unwrap_or(false)
                        });
                    if !deferred {
                        sync_surface_display(surface, gl_area, false);
                    }
                }
            }

            if had_focus.get() && !gl_area.is_focus() {
                let gl_for_focus = gl_for_resize.clone();
                let had_focus = had_focus.clone();
                glib::idle_add_local_once(move || {
                    // Another pane may have received focus while layout completed.
                    if had_focus.get() && !gl_for_focus.is_focus() {
                        gl_for_focus.grab_focus();
                    }
                });
            }
        });
        track_signal(&signal_handlers, &gl_area, handler);
    }

    // Keyboard input
    //
    // Send key events with the text field populated. Ghostty uses the
    // text field for actual character input and the keycode for bindings.
    // Do NOT use ghostty_surface_text() for regular typing — Ghostty
    // treats that as a paste, causing "pasting..." indicators in apps.
    {
        let sc_press = surface_cell.clone();
        let sc_release = surface_cell.clone();
        let pane_ime_press = pane_ime.clone();
        let pane_ime_release = pane_ime.clone();
        let motion_for_key_press = motion_coalescer.clone();
        let motion_for_key_release = motion_coalescer.clone();
        let key_controller = gtk::EventControllerKey::new();
        key_controller.connect_key_pressed(move |ctrl, keyval, keycode, modifier| {
            if let Some(surface) = *sc_press.borrow() {
                // Flush queued pointer motion before key handling so Ctrl+link
                // modifiers and mouse-hide-while-typing cannot be clobbered by
                // a pre-keypress tick callback.
                motion_for_key_press.flush_to_surface(surface);
                let current_event = ctrl
                    .current_event()
                    .and_then(|event| event.downcast::<gtk::gdk::KeyEvent>().ok());
                let widget = ctrl.widget();

                if let Some(current_event) = current_event.as_ref() {
                    pane_ime_press.state.borrow_mut().begin_key_event();

                    let filter_outcome =
                        crate::ime::filter_key_event(surface, &pane_ime_press, current_event);
                    if filter_outcome == crate::ime::ImeFilterOutcome::ConsumeForIme {
                        pane_ime_press.state.borrow_mut().finish_key_event();
                        return glib::Propagation::Stop;
                    }
                }

                let mut event = translate_key_event(
                    GHOSTTY_ACTION_PRESS,
                    widget.as_ref(),
                    current_event.as_ref(),
                    keyval,
                    keycode,
                    modifier,
                );
                let pending_text = pane_ime_press.state.borrow_mut().take_pending_key_text();
                let stack_text = if pending_text.is_none() {
                    StackKeyText::from_keyval(keyval)
                } else {
                    None
                };
                if let Some(ref ct) = pending_text {
                    event.input.text = ct.as_ptr();
                } else if let Some(ref st) = stack_text {
                    event.input.text = st.as_ptr();
                }

                let consumed = unsafe {
                    ghostty_surface_key_with_key(surface, event.input, event.resolved_key)
                };
                if consumed && pane_ime_press.state.borrow().composing {
                    crate::ime::reset_after_consumed_compose(surface, &pane_ime_press);
                }
                pane_ime_press.state.borrow_mut().finish_key_event();
                if consumed {
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });

        key_controller.connect_key_released(move |ctrl, keyval, keycode, modifier| {
            if let Some(surface) = *sc_release.borrow() {
                motion_for_key_release.flush_to_surface(surface);
                let current_event = ctrl
                    .current_event()
                    .and_then(|event| event.downcast::<gtk::gdk::KeyEvent>().ok());
                let widget = ctrl.widget();

                if let Some(current_event) = current_event.as_ref() {
                    pane_ime_release.state.borrow_mut().begin_key_event();

                    let filter_outcome =
                        crate::ime::filter_key_event(surface, &pane_ime_release, current_event);
                    if filter_outcome == crate::ime::ImeFilterOutcome::ConsumeForIme {
                        pane_ime_release.state.borrow_mut().finish_key_event();
                        return;
                    }
                }

                let event = translate_key_event(
                    GHOSTTY_ACTION_RELEASE,
                    widget.as_ref(),
                    current_event.as_ref(),
                    keyval,
                    keycode,
                    modifier,
                );
                unsafe { ghostty_surface_key_with_key(surface, event.input, event.resolved_key) };
                pane_ime_release.state.borrow_mut().finish_key_event();
            }
        });

        controllers
            .borrow_mut()
            .push(key_controller.clone().upcast());
        gl_area.add_controller(key_controller);
    }

    // Mouse buttons (also handles click-to-focus) — skip right-click (handled below)
    {
        let surface_cell = surface_cell.clone();
        let click = gtk::GestureClick::new();
        click.set_button(0); // all buttons
        let sc = surface_cell.clone();
        let gl_for_focus = gl_area.clone();
        let had_focus = had_focus.clone();
        let motion_for_press = motion_coalescer.clone();
        click.connect_pressed(move |gesture, _n, x, y| {
            let btn = gesture.current_button();
            // Grab keyboard focus on any click
            request_terminal_focus(&gl_for_focus, &had_focus);
            // Skip right-click — context menu handles it
            if btn == 3 {
                return;
            }
            if let Some(surface) = *sc.borrow() {
                let button = match btn {
                    1 => GHOSTTY_MOUSE_LEFT,
                    2 => GHOSTTY_MOUSE_MIDDLE,
                    _ => GHOSTTY_MOUSE_UNKNOWN,
                };
                let mods = translate_mouse_mods(gesture.current_event_state());
                motion_for_press.record_sent(x, y, mods);
                unsafe {
                    ghostty_surface_mouse_pos(surface, x, y, mods);
                    ghostty_surface_mouse_button(surface, GHOSTTY_MOUSE_PRESS, button, mods);
                }
            }
        });
        let sc2 = surface_cell.clone();
        let motion_for_release = motion_coalescer.clone();
        click.connect_released(move |gesture, _n, x, y| {
            let btn = gesture.current_button();
            if btn == 3 {
                return;
            }
            if let Some(surface) = *sc2.borrow() {
                let button = match btn {
                    1 => GHOSTTY_MOUSE_LEFT,
                    2 => GHOSTTY_MOUSE_MIDDLE,
                    _ => GHOSTTY_MOUSE_UNKNOWN,
                };
                let mods = translate_mouse_mods(gesture.current_event_state());
                motion_for_release.record_sent(x, y, mods);
                unsafe {
                    ghostty_surface_mouse_pos(surface, x, y, mods);
                    ghostty_surface_mouse_button(surface, GHOSTTY_MOUSE_RELEASE, button, mods);
                }
            }
        });
        controllers.borrow_mut().push(click.clone().upcast());
        gl_area.add_controller(click);
    }

    // Right-click context menu
    {
        let sc = surface_cell.clone();
        let callbacks = callbacks.clone();
        let gl = gl_area.clone();
        let overlay = overlay.clone();
        let motion_for_right_click = motion_coalescer.clone();
        let right_click = gtk::GestureClick::new();
        right_click.set_button(3);
        right_click.connect_pressed(move |gesture, _n, x, y| {
            let surface = *sc.borrow();
            motion_for_right_click.clear();
            let mods = translate_mouse_mods(gesture.current_event_state());
            show_terminal_context_menu(&gl, &overlay, surface, &callbacks, x, y, mods);
            gesture.set_state(gtk::EventSequenceState::Claimed);
        });
        controllers.borrow_mut().push(right_click.clone().upcast());
        gl_area.add_controller(right_click);
    }

    let precision_scroll = Rc::new(Cell::new(false));

    // Mouse motion (frame-coalesced to avoid 1000 Hz renderer_state.mutex contention)
    {
        let surface_cell_for_enter = surface_cell.clone();
        let surface_cell_for_motion = surface_cell.clone();
        let surface_cell_for_leave = surface_cell.clone();
        let gl_for_focus = gl_area.clone();
        let gl_for_motion = gl_area.downgrade();
        let had_focus = had_focus.clone();
        let callbacks = callbacks.clone();
        let cursor_pos_enter = cursor_pos.clone();
        let cursor_pos_motion = cursor_pos.clone();
        let link_popover_motion = link_popover.clone();
        let link_popover_leave = link_popover.clone();
        let last_popover_point_motion = last_popover_point.clone();
        let last_popover_point_leave = last_popover_point.clone();
        let motion_for_enter = motion_coalescer.clone();
        let motion_for_move = motion_coalescer.clone();
        let motion_for_leave = motion_coalescer.clone();
        let precision_scroll_leave = precision_scroll.clone();
        let motion = gtk::EventControllerMotion::new();
        motion.connect_enter(move |ctrl, x, y| {
            if !gl_for_focus.is_focus() && (callbacks.borrow().hover_focus)() {
                // Match common Hyprland/Omarchy-style focus-follows-mouse behavior:
                // as soon as the pointer enters a terminal, focus it so typing works
                // immediately without an extra click.
                request_terminal_focus(&gl_for_focus, &had_focus);
            }

            cursor_pos_enter.set((x, y));
            if let Some(surface) = *surface_cell_for_enter.borrow() {
                let mods = translate_mouse_mods(ctrl.current_event_state());
                motion_for_enter.record_sent(x, y, mods);
                unsafe { ghostty_surface_mouse_pos(surface, x, y, mods) };
            }
        });
        motion.connect_motion(move |ctrl, x, y| {
            cursor_pos_motion.set((x, y));
            // Keep the URL preview tracking the cursor while it stays inside
            // a clickable link region (Ghostty only emits MOUSE_OVER_LINK
            // on enter/leave, not on every motion).
            if link_popover_motion.get_visible() {
                update_link_popover_anchor(&link_popover_motion, &last_popover_point_motion, x, y);
            }
            if surface_cell_for_motion.borrow().is_none() {
                return;
            }
            let Some(gl_area) = gl_for_motion.upgrade() else {
                return;
            };
            let mods = translate_mouse_mods(ctrl.current_event_state());
            let scale = gl_area.scale_factor().max(1) as f64;
            if !motion_for_move.queue(x, y, mods, scale) {
                return;
            }
            if !gl_area.is_mapped() {
                if let Some(surface) = *surface_cell_for_motion.borrow() {
                    motion_for_move.flush_to_surface(surface);
                }
                return;
            }
            if motion_for_move.tick_id.borrow().is_none() {
                let surface_cell = surface_cell_for_motion.clone();
                let coalescer = motion_for_move.clone();
                let tick_id = gl_area.add_tick_callback(move |_, _| {
                    coalescer.tick_id.borrow_mut().take();
                    if let Some(surface) = *surface_cell.borrow() {
                        coalescer.flush_to_surface(surface);
                    }
                    glib::ControlFlow::Break
                });
                *motion_for_move.tick_id.borrow_mut() = Some(tick_id);
            }
        });
        motion.connect_leave(move |ctrl| {
            precision_scroll_leave.set(false);
            last_popover_point_leave.set(None);
            if link_popover_leave.get_visible() {
                link_popover_leave.popdown();
            }
            let event_state = ctrl.current_event_state();
            if !should_send_pointer_leave(event_state) {
                // Keep drag-selection and TUI mouse drag intact when the
                // pointer crosses out of the GLArea while a button is held.
                return;
            }
            motion_for_leave.cancel_and_clear();
            if let Some(surface) = *surface_cell_for_leave.borrow() {
                let mods = translate_mouse_mods(event_state);
                unsafe { ghostty_surface_mouse_pos(surface, -1.0, -1.0, mods) };
            }
        });
        controllers.borrow_mut().push(motion.clone().upcast());
        gl_area.add_controller(motion);
    }

    // Mouse scroll (supports both smooth touchpad precision scrolling and discrete mouse wheels)
    {
        let surface_cell = surface_cell.clone();
        let motion_for_scroll = motion_coalescer.clone();
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        {
            let precision_scroll = precision_scroll.clone();
            scroll.connect_scroll_begin(move |_| {
                precision_scroll.set(true);
            });
        }
        {
            let precision_scroll = precision_scroll.clone();
            scroll.connect_scroll_end(move |_| {
                precision_scroll.set(false);
            });
        }
        let precision_scroll_scroll = precision_scroll.clone();
        scroll.connect_scroll(move |ctrl, dx, dy| {
            if let Some(surface) = *surface_cell.borrow() {
                motion_for_scroll.flush_to_surface(surface);
                let scale_factor = ctrl
                    .widget()
                    .map(|widget| widget.scale_factor())
                    .unwrap_or(1);
                let (x, y, scroll_mods) = encode_terminal_scroll(
                    dx,
                    dy,
                    scale_factor,
                    ctrl.unit(),
                    precision_scroll_scroll.get(),
                );
                unsafe { ghostty_surface_mouse_scroll(surface, x, y, scroll_mods) };
            }
            glib::Propagation::Stop
        });
        controllers.borrow_mut().push(scroll.clone().upcast());
        gl_area.add_controller(scroll);
    }

    // Focus
    {
        let surface_cell = surface_cell.clone();
        let had_focus_enter = had_focus.clone();
        let had_focus_leave = had_focus.clone();
        let im_context_enter = im_context.clone();
        let im_context_leave = im_context.clone();
        let im_fallback_enter = im_fallback.clone();
        let im_fallback_leave = im_fallback.clone();
        let pane_ime_enter = pane_ime.clone();
        let pane_ime_leave = pane_ime.clone();
        let precision_scroll_focus_leave = precision_scroll.clone();
        let focus_ctrl = gtk::EventControllerFocus::new();
        let sc = surface_cell.clone();
        focus_ctrl.connect_enter(move |_| {
            had_focus_enter.set(true);
            pane_ime_enter.invalidate_cursor_location();
            im_context_enter.focus_in();
            im_fallback_enter.focus_in();
            if let Some(surface) = *sc.borrow() {
                unsafe { ghostty_surface_set_focus(surface, true) };
            }
        });
        focus_ctrl.connect_leave(move |_| {
            had_focus_leave.set(false);
            precision_scroll_focus_leave.set(false);
            pane_ime_leave.invalidate_cursor_location();
            im_context_leave.focus_out();
            im_fallback_leave.focus_out();
            if let Some(surface) = *surface_cell.borrow() {
                unsafe { ghostty_surface_set_focus(surface, false) };
            }
        });
        controllers.borrow_mut().push(focus_ctrl.clone().upcast());
        gl_area.add_controller(focus_ctrl);
    }

    // File drop: accept files dragged from a file manager and paste their
    // shell-escaped paths into the terminal.
    {
        let surface_cell = surface_cell.clone();
        let drop_target = gtk::DropTarget::new(
            gtk::gdk::FileList::static_type(),
            gtk::gdk::DragAction::COPY,
        );
        drop_target.connect_drop(move |_target, value, _x, _y| {
            let Some(surface) = *surface_cell.borrow() else {
                return false;
            };
            let Ok(file_list) = value.get::<gtk::gdk::FileList>() else {
                return false;
            };
            let Some(text) = dropped_file_text(&file_list) else {
                return false;
            };

            unsafe {
                ghostty_surface_text(surface, text.as_ptr(), text.as_bytes().len());
            }
            true
        });
        controllers.borrow_mut().push(drop_target.clone().upcast());
        gl_area.add_controller(drop_target);
    }

    // On unrealize: deinit GL resources but keep the surface alive.
    // GTK unrealizes widgets during reparenting (splits), and we need
    // the terminal/pty to survive. The GL resources will be recreated
    // in connect_realize when the widget is re-realized.
    {
        let surface_cell = surface_cell.clone();
        let link_popover = link_popover.clone();
        let display_realized = display_realized.clone();
        let pane_ime = pane_ime.clone();
        let motion_for_unrealize = motion_coalescer.clone();
        let handler = gl_area.connect_unrealize(move |gl_area| {
            motion_for_unrealize.cancel_and_clear();
            pane_ime.detach();
            link_popover.popdown();
            let Some(surface) = *surface_cell.borrow() else {
                return;
            };
            // Unlike the realize path, this does not gate on
            // `gl_area.error()`. GTK destroys the context once these handlers
            // return, so staying realized after a failed `make_current` would
            // make the next realize suppress itself and leave the renderer
            // bound to a dead context.
            if display_realized.begin_unrealize() {
                gl_area.make_current();
                unsafe { ghostty_surface_display_unrealized(surface) };
            }
        });
        track_signal(&signal_handlers, &gl_area, handler);
    }

    // Explicit tab and pane teardown normally shuts down the surface first.
    // Keep widget destruction as a fallback for any future removal path.
    {
        let handle = handle.clone();
        root.connect_destroy(move |_| {
            handle.shutdown();
        });
    }

    TerminalWidget {
        root: root.upcast(),
        handle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        // libepoxy exports a dispatch pointer, not a directly callable symbol.
        static mut epoxy_glGetString: unsafe extern "C" fn(u32) -> *const u8;
    }

    fn current_gl_string(name: u32) -> String {
        assert!(gtk::gdk::GLContext::current().is_some());
        // The graphical test has made its live terminal context current.
        let value = unsafe { epoxy_glGetString(name) };
        assert!(!value.is_null(), "OpenGL string {name:#x} unavailable");
        unsafe { std::ffi::CStr::from_ptr(value.cast()) }
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn submenu_popovers_never_grab() {
        gtk::init().expect("GTK display required");
        let popover = gtk::Popover::new();
        assert!(
            popover.is_autohide(),
            "GTK still defaults submenus to a grab"
        );
        let button = build_submenu_button("IDs", &popover);
        // A grabbing submenu spends the next click dismissing itself, which
        // makes every context-menu item below it need two clicks.
        assert!(!popover.is_autohide());
        assert_eq!(button.popover().as_ref(), Some(&popover));
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn clipboard_toast_never_retains_its_terminal() {
        gtk::init().expect("GTK display required");
        let context = glib::MainContext::default();

        // Dropped while the auto-dismiss timeout is still pending.
        let overlay = gtk::Overlay::new();
        show_clipboard_toast(&overlay);
        let toast = overlay.last_child().expect("toast").downgrade();
        let weak_overlay = overlay.downgrade();
        drop(overlay);
        assert!(weak_overlay.upgrade().is_none(), "timeout kept the overlay");
        assert!(toast.upgrade().is_none(), "toast outlived its overlay");

        // Dismissed by its timeout, and freed then.
        let overlay = gtk::Overlay::new();
        show_clipboard_toast(&overlay);
        let toast = overlay.last_child().expect("toast").downgrade();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while toast.upgrade().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "toast never dismissed itself"
            );
            if !context.iteration(false) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(
            overlay.first_child().is_none(),
            "dismissal left a widget behind"
        );
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn repeated_copies_show_a_single_clipboard_toast() {
        gtk::init().expect("GTK display required");
        let context = glib::MainContext::default();
        let run_until = |deadline: std::time::Instant| {
            while std::time::Instant::now() < deadline {
                if !context.iteration(false) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        let start = std::time::Instant::now();
        let overlay = gtk::Overlay::new();
        show_clipboard_toast(&overlay);
        let first = overlay.last_child().expect("toast").downgrade();
        run_until(start + Duration::from_secs(1));
        for _ in 0..2 {
            show_clipboard_toast(&overlay);
        }
        assert!(
            first.upgrade().is_none(),
            "a new copy did not restart the toast"
        );
        let last = overlay.last_child().expect("toast").downgrade();

        // Past the first copy's 2 s, the last copy's toast is still up.
        run_until(start + Duration::from_millis(2500));
        assert!(
            last.upgrade().is_some_and(|toast| toast.parent().is_some()),
            "the first copy's timeout dismissed the last copy's toast"
        );
        let mut toasts = 0;
        let mut child = overlay.first_child();
        while let Some(widget) = child {
            toasts += usize::from(widget.has_css_class("limux-toast"));
            child = widget.next_sibling();
        }
        assert_eq!(toasts, 1, "each copy stacked another toast");
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn context_menu_outside_a_workspace_offers_only_terminal_actions() {
        gtk::init().expect("GTK display required");
        let labels = |in_workspace: bool| {
            let gl_area = gtk::GLArea::new();
            let overlay = gtk::Overlay::new();
            overlay.set_child(Some(&gl_area));
            let mut callbacks = TerminalCallbacks::disconnected();
            callbacks.in_workspace = in_workspace;
            let callbacks = Rc::new(RefCell::new(callbacks));
            let menu =
                build_terminal_context_menu(&gl_area, &overlay, None, &callbacks, 10.0, 10.0, 0);
            let mut labels = Vec::new();
            let mut child = menu.child().and_then(|items| items.first_child());
            while let Some(widget) = child {
                labels.push(if let Some(button) = widget.downcast_ref::<gtk::Button>() {
                    button.label().unwrap_or_default().to_string()
                } else if let Some(button) = widget.downcast_ref::<gtk::MenuButton>() {
                    button.label().unwrap_or_default().to_string()
                } else {
                    "---".to_string()
                });
                child = widget.next_sibling();
            }
            menu.emit_by_name::<()>("closed", &[]);
            labels
        };
        assert_eq!(labels(false), ["Copy", "Paste", "---", "Clear"]);
        assert_eq!(
            labels(true),
            [
                "Copy",
                "Paste",
                "---",
                "IDs",
                "---",
                "Browser",
                "Split Right",
                "Split Down",
                "Keybinds",
                "---",
                "Clear"
            ]
        );
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn context_menu_never_retains_its_terminal() {
        gtk::init().expect("GTK display required");
        let gl_area = gtk::GLArea::new();
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&gl_area));
        let callbacks = Rc::new(RefCell::new(TerminalCallbacks::disconnected()));
        let menu = build_terminal_context_menu(&gl_area, &overlay, None, &callbacks, 10.0, 10.0, 0);
        menu.emit_by_name::<()>("closed", &[]);
        assert!(menu.parent().is_none(), "closing left the menu attached");

        // The closed menu outlives its terminal, as GTK 4.22 keeps one closed
        // with the focus inside it alive: its items must not keep the terminal.
        let weak_gl_area = gl_area.downgrade();
        let weak_overlay = overlay.downgrade();
        drop((gl_area, overlay));
        assert!(
            weak_gl_area.upgrade().is_none(),
            "the context menu kept the GL area"
        );
        assert!(
            weak_overlay.upgrade().is_none(),
            "the context menu kept the overlay"
        );
        drop(menu);
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn context_menu_the_compositor_refuses_is_detached() {
        gtk::init().expect("GTK display required");
        let gl_area = gtk::GLArea::new();
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&gl_area));
        let window = gtk::Window::builder().child(&overlay).build();
        window.present();
        assert!(widget_has_native_surface(&gl_area));

        // The headless smoke compositor has no seat, so it refuses the menu's
        // popup grab, as a compositor does for a grab it rejects: GTK then
        // never emits `closed`. A presented menu may stay; a refused one not.
        let callbacks = Rc::new(RefCell::new(TerminalCallbacks::disconnected()));
        show_terminal_context_menu(&gl_area, &overlay, None, &callbacks, 10.0, 10.0, 0);
        if let Some(menu) = gl_area.first_child() {
            assert!(
                menu.is_mapped(),
                "a menu the compositor refused stayed attached"
            );
            menu.downcast::<gtk::Popover>()
                .expect("context menu")
                .popdown();
        }
        window.close();
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn detach_after_repaint_waits_for_a_frame_without_the_widget() {
        gtk::init().expect("GTK display required");
        let context = glib::MainContext::default();

        // A widget in no frame is detached at once.
        let loose = gtk::Label::new(None);
        let detached = Rc::new(Cell::new(false));
        detach_after_repaint(loose.upcast_ref(), {
            let detached = detached.clone();
            move || detached.set(true)
        });
        assert!(detached.get());

        let shown = gtk::Label::new(Some("frame"));
        let window = gtk::Window::builder().child(&shown).build();
        window.present();
        let clock = shown
            .frame_clock()
            .expect("presented widget has a frame clock");
        let wait_for_paint_of = |widget: &gtk::Widget| {
            let painted = Rc::new(Cell::new(false));
            let id = clock.connect_after_paint({
                let painted = painted.clone();
                let widget = widget.clone();
                move |_| painted.set(painted.get() || widget.is_mapped())
            });
            while !painted.get() {
                context.iteration(true);
            }
            clock.disconnect(id);
        };
        let detach_and_wait = |widget: &gtk::Widget| {
            let hidden_at = clock.frame_counter();
            let detached_at = Rc::new(Cell::new(None));
            detach_after_repaint(widget, {
                let clock = clock.clone();
                let detached_at = detached_at.clone();
                move || detached_at.set(Some(clock.frame_counter()))
            });
            assert!(!widget.is_visible());
            assert_eq!(detached_at.get(), None);
            while detached_at.get().is_none() {
                context.iteration(true);
            }
            (hidden_at, detached_at.get().unwrap())
        };

        wait_for_paint_of(shown.upcast_ref());
        let (hidden_at, detached_at) = detach_and_wait(shown.upcast_ref());
        assert!(
            detached_at > hidden_at,
            "detached before a frame without the widget was painted"
        );

        // Unmapped because its parent was just hidden, it is still in the last
        // frame, so it waits for a newer one too.
        let inner = gtk::Label::new(Some("inner"));
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.append(&inner);
        window.set_child(Some(&outer));
        wait_for_paint_of(inner.upcast_ref());
        outer.set_visible(false);
        assert!(!inner.is_mapped());
        let (hidden_at, detached_at) = detach_and_wait(inner.upcast_ref());
        assert!(
            detached_at > hidden_at,
            "detached an unmapped widget the last frame still showed"
        );

        // Hidden mid-frame, the frame under way may already hold the widget,
        // so detaching waits for the next one. The tick keeps frames coming.
        let midframe = gtk::Label::new(Some("mid-frame"));
        window.set_child(Some(&midframe));
        let hidden_at = Rc::new(Cell::new(None));
        let detached_at = Rc::new(Cell::new(None));
        let tick = window.add_tick_callback({
            let hidden_at = hidden_at.clone();
            let detached_at = detached_at.clone();
            move |_, clock| {
                if hidden_at.get().is_none() && midframe.is_mapped() {
                    hidden_at.set(Some(clock.frame_counter()));
                    let detached_at = detached_at.clone();
                    let clock = clock.clone();
                    detach_after_repaint(midframe.upcast_ref(), move || {
                        detached_at.set(Some(clock.frame_counter()))
                    });
                }
                glib::ControlFlow::Continue
            }
        });
        while detached_at.get().is_none() {
            context.iteration(true);
        }
        tick.remove();
        assert!(
            detached_at.get() > hidden_at.get(),
            "detached in the frame it was hidden in"
        );

        // A main loop kept busy past the fallback delay still paints the
        // frame without the widget before detaching it.
        let busy = gtk::Label::new(Some("busy"));
        window.set_child(Some(&busy));
        wait_for_paint_of(busy.upcast_ref());
        let hidden_at = clock.frame_counter();
        let detached_at = Rc::new(Cell::new(None));
        detach_after_repaint(busy.upcast_ref(), {
            let clock = clock.clone();
            let detached_at = detached_at.clone();
            move || detached_at.set(Some(clock.frame_counter()))
        });
        std::thread::sleep(Duration::from_millis(150));
        while detached_at.get().is_none() {
            context.iteration(true);
        }
        assert!(
            detached_at.get().unwrap() > hidden_at,
            "the fallback detached before a pending paint"
        );
        window.close();
    }

    #[test]
    #[ignore = "requires an isolated X11 display, IBus daemon and Ghostty resources"]
    fn ime_context_follows_terminal_realize_lifecycle() {
        crate::prepare_ghostty_runtime();
        gtk::init().expect("GTK display required");
        assert_eq!(
            gtk::gdk::Display::default().unwrap().type_().name(),
            "GdkX11Display"
        );
        init_ghostty();

        let terminal = create_terminal(
            Some("/tmp"),
            TerminalOptions {
                startup_command: Some("/bin/sh".to_string()),
                ..TerminalOptions::default()
            },
            TerminalCallbacks::disconnected(),
        );
        let im = &terminal.handle.pane_ime.primary;
        im.set_context_id(Some("ibus"));
        assert_eq!(im.context_id().as_str(), "ibus");
        let window = gtk::Window::builder()
            .default_width(640)
            .default_height(480)
            .child(&terminal.root)
            .build();
        window.present();
        assert!(terminal.handle.surface_cell.borrow().is_some());

        let drain_for = |duration| {
            let context = glib::MainContext::default();
            let deadline = std::time::Instant::now() + duration;
            while std::time::Instant::now() < deadline {
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        // IBus creates its remote input context asynchronously. Let that
        // finish before focus_in queues its cursor-location idle callback.
        drain_for(Duration::from_secs(1));
        eprintln!("testing realized terminal with IBus input context");
        im.focus_out();
        im.focus_in();
        im.focus_out();
        window.set_child(gtk::Widget::NONE);
        assert!(!terminal.handle.gl_area.is_realized());
        assert!(terminal.handle.gl_area.native().is_none());
        // IBus 1.5.29 dereferences a NULL GdkSurface here if the context
        // still owns the now-unrooted GLArea. focus_out alone is insufficient.
        drain_for(Duration::from_millis(100));

        for iteration in 0..2 {
            window.set_child(Some(&terminal.root));
            assert!(terminal.handle.gl_area.is_realized());
            terminal.handle.focus_surface();
            im.focus_in();
            im.set_cursor_location(&gtk::gdk::Rectangle::new(
                100 + iteration,
                1,
                17 + iteration,
                19,
            ));
            drain_for(Duration::from_millis(100));
            im.focus_out();
            im.focus_in();
            window.set_child(gtk::Widget::NONE);
            drain_for(Duration::from_millis(100));
        }

        window.set_child(Some(&terminal.root));
        im.focus_in();
        terminal.handle.shutdown();
        im.set_cursor_location(&gtk::gdk::Rectangle::new(1, 1, 23, 29));
        window.set_child(gtk::Widget::NONE);
        drain_for(Duration::from_millis(100));
        // A retained handle must stay shut down if its widget is reparented.
        window.set_child(Some(&terminal.root));
        assert!(terminal.handle.surface_cell.borrow().is_none());
        im.focus_out();
        im.focus_in();
        im.set_cursor_location(&gtk::gdk::Rectangle::new(2, 2, 23, 29));
        window.set_child(gtk::Widget::NONE);
        drain_for(Duration::from_millis(100));
        terminal.handle.shutdown();

        // A pending request survives reparenting into a hidden stack page.
        let background = create_terminal(
            Some("/tmp"),
            TerminalOptions {
                startup_command: Some("/bin/sh".to_string()),
                ..TerminalOptions::default()
            },
            TerminalCallbacks::disconnected(),
        );
        let im = &background.handle.pane_ime.primary;
        im.set_context_id(Some("ibus"));
        background.handle.realize_in_background();
        assert!(!background.handle.gl_area.is_realized());
        let stack = gtk::Stack::new();
        let foreground = gtk::Entry::new();
        stack.add_named(&foreground, Some("foreground"));
        stack.add_named(&background.root, Some("background"));
        // Foreground terminal work must not starve a rooted background request.
        let busy =
            glib::idle_add_local_full(glib::Priority::DEFAULT, || glib::ControlFlow::Continue);
        window.set_child(Some(&stack));
        foreground.grab_focus();
        drain_for(Duration::from_secs(1));
        assert!(background.handle.surface_cell.borrow().is_some());
        busy.remove();
        assert!(!background.root.is_mapped());
        assert!(!background.handle.gl_area.is_mapped());
        assert_eq!(stack.visible_child_name().as_deref(), Some("foreground"));
        assert!(gtk::prelude::GtkWindowExt::focus(&window)
            .is_some_and(|focus| focus.is_ancestor(&foreground)));
        im.focus_in();
        im.set_cursor_location(&gtk::gdk::Rectangle::new(1, 1, 41, 43));
        drain_for(Duration::from_millis(100));
        background.handle.shutdown();
        im.focus_out();
        im.focus_in();
        im.set_cursor_location(&gtk::gdk::Rectangle::new(1, 1, 23, 29));
        stack.set_visible_child_name("background");
        drain_for(Duration::from_millis(100));
        assert!(background.handle.surface_cell.borrow().is_none());
        window.set_child(gtk::Widget::NONE);

        let unshown = create_terminal(
            Some("/tmp"),
            TerminalOptions::default(),
            TerminalCallbacks::disconnected(),
        );
        let im = &unshown.handle.pane_ime.primary;
        im.set_context_id(Some("ibus"));
        unshown.handle.shutdown();
        window.set_child(Some(&unshown.root));
        assert!(unshown.handle.surface_cell.borrow().is_none());
        im.focus_in();
        im.set_cursor_location(&gtk::gdk::Rectangle::new(1, 1, 31, 37));
        drain_for(Duration::from_millis(100));
        window.set_child(gtk::Widget::NONE);
        drain_for(Duration::from_millis(100));
        window.close();
    }

    #[test]
    #[ignore = "requires a graphical display and Ghostty resources"]
    fn terminal_sequences_keep_their_text_and_target() {
        crate::prepare_ghostty_runtime();
        gtk::init().expect("GTK display required");
        init_ghostty();

        let notifications = Rc::new(RefCell::new(Vec::new()));
        let directories = Rc::new(RefCell::new(Vec::new()));
        let mut callbacks = TerminalCallbacks::disconnected();
        callbacks.copy_selection_to_clipboard = Box::new(|| true);
        callbacks.on_desktop_notification = Box::new({
            let notifications = notifications.clone();
            move |title, body, _| {
                notifications
                    .borrow_mut()
                    .push((title.to_string(), body.to_string()))
            }
        });
        callbacks.on_pwd_changed = Box::new({
            let directories = directories.clone();
            move |pwd| directories.borrow_mut().push(pwd.to_string())
        });

        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("sequences.sh");
        let (primary, standard) = (temp.path().join("primary"), temp.path().join("standard"));
        let body = "x".to_string() + &"完了".repeat(50);
        std::fs::write(
            &script,
            format!(
                "printf '\\033]777;notify;done;{body}\\007'\n\
                 for path in /tmp /tmp/%ff; do printf '\\033]7;file://localhost%s\\007' $path; done\n\
                 printf '\\033]7;\\007'\n\
                 while ! [ -e '{}' ]; do sleep 0.05; done\n\
                 printf '\\033]52;p;cHJpbWFyeQ==\\007'\n\
                 while ! [ -e '{}' ]; do sleep 0.05; done\n\
                 printf '\\033]52;c;Y2Fm6Q==\\007'\n\
                 sleep 30\n",
                primary.display(),
                standard.display()
            ),
        )
        .unwrap();
        let terminal = create_terminal(
            Some("/tmp"),
            TerminalOptions {
                startup_command: Some(format!("/bin/sh {}", script.display())),
                ..TerminalOptions::default()
            },
            callbacks,
        );
        let window = gtk::Window::builder().child(&terminal.root).build();
        window.present();
        let wait_for = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "timed out: {what}");
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let display = gtk::gdk::Display::default().unwrap();
        let text = |clipboard: gtk::gdk::Clipboard| {
            let value = clipboard
                .content()
                .and_then(|content| content.value(String::static_type()).ok());
            value.and_then(|value| value.get::<String>().ok())
        };
        display.clipboard().set_text("mine");

        wait_for("the notification", &|| !notifications.borrow().is_empty());
        assert_eq!(
            *notifications.borrow(),
            [("done".to_string(), body[..253].to_string())]
        );

        std::fs::write(primary, "").unwrap();
        wait_for("the primary selection", &|| {
            text(display.primary_clipboard()).as_deref() == Some("primary")
        });
        assert_eq!(text(display.clipboard()).as_deref(), Some("mine"));
        // The directory reports came before this write.
        assert_eq!(*directories.borrow(), ["/tmp"]);

        std::fs::write(standard, "").unwrap();
        wait_for("the clipboard", &|| {
            text(display.clipboard()).as_deref() != Some("mine")
        });
        assert_eq!(text(display.clipboard()).as_deref(), Some("caf\u{fffd}"));

        terminal.handle.shutdown();
        window.close();
    }

    #[test]
    #[ignore = "requires a graphical display and Ghostty resources"]
    fn shutdown_with_pending_terminal_messages() {
        crate::prepare_ghostty_runtime();
        gtk::init().expect("GTK display required");
        init_ghostty();

        let terminal = create_terminal(
            Some("/tmp"),
            TerminalOptions {
                startup_command: Some(
                    "/bin/sh -c 'printf \"FLOOD_READY\\n\"; i=0; while [ $i -lt 256 ]; do printf \"\\033]2;busy\\007\"; i=$((i+1)); done; sleep 30'"
                        .to_string(),
                ),
                ..TerminalOptions::default()
            },
            TerminalCallbacks::disconnected(),
        );
        let window = gtk::Window::builder()
            .default_width(640)
            .default_height(480)
            .child(&terminal.root)
            .build();
        window.present();
        assert!(terminal.handle.surface_cell.borrow().is_some());

        // Do not iterate the main context: the reader must encounter app
        // mailbox backpressure before shutdown joins it on this thread.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !terminal
            .handle
            .read_viewport_text()
            .is_some_and(|text| text.contains("FLOOD_READY"))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "terminal did not start"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        eprintln!("closing terminal with pending title updates");
        terminal.handle.shutdown();
        assert!(terminal.handle.surface_cell.borrow().is_none());
        window.close();
    }

    #[test]
    #[ignore = "requires a graphical display and Ghostty resources"]
    fn shutdown_uses_the_terminal_gl_context() {
        crate::prepare_ghostty_runtime();
        gtk::init().expect("GTK display required");
        init_ghostty();

        // Shutdown before realization must detach the preview too. This path
        // has no surface entry, so cleanup cannot rely on SURFACE_MAP.
        let unrealized = create_terminal(
            Some("/tmp"),
            TerminalOptions::default(),
            TerminalCallbacks::disconnected(),
        );
        assert!(unrealized.handle.link_popover.parent().is_some());
        unrealized.handle.shutdown();
        assert!(unrealized.handle.link_popover.parent().is_none());
        unrealized.handle.shutdown();

        let terminal = create_terminal(
            Some("/tmp"),
            TerminalOptions {
                startup_command: Some("/bin/sh".to_string()),
                ..TerminalOptions::default()
            },
            TerminalCallbacks::disconnected(),
        );
        let other_area = gtk::GLArea::new();
        let contents = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        contents.append(&terminal.root);
        contents.append(&other_area);
        let window = gtk::Window::builder()
            .default_width(640)
            .default_height(480)
            .child(&contents)
            .build();
        window.present();
        assert!(terminal.handle.surface_cell.borrow().is_some());
        assert!(terminal.handle.link_popover.parent().is_some());
        let terminal_context = terminal.handle.gl_area.context().expect("terminal context");
        assert_eq!(terminal_context.api(), gtk::gdk::GLAPI::GL);
        terminal_context.make_current();
        assert_eq!(
            gtk::gdk::GLContext::current(),
            Some(terminal_context.clone())
        );
        let vendor = current_gl_string(0x1f00); // GL_VENDOR
        let renderer = current_gl_string(0x1f01); // GL_RENDERER
        let version = current_gl_string(0x1f02); // GL_VERSION
        println!(
            "terminal GL: {}",
            serde_json::json!({ "vendor": vendor, "renderer": renderer, "version": version })
        );
        other_area.make_current();
        assert!(other_area.error().is_none());
        assert_ne!(
            gtk::gdk::GLContext::current(),
            Some(terminal_context.clone())
        );

        terminal.handle.shutdown();

        assert_eq!(gtk::gdk::GLContext::current(), Some(terminal_context));
        assert!(terminal.handle.surface_cell.borrow().is_none());
        assert!(terminal.handle.link_popover.parent().is_none());
        terminal.handle.shutdown(); // A second close must remain harmless.
        window.close();

        // A deliberate renderer mismatch must fail only after terminal cleanup.
        if std::env::var("LIMUX_SMOKE_GRAPHICS").as_deref() == Ok("hardware") {
            let renderer_lower = renderer.to_ascii_lowercase();
            assert!(
                ![
                    "llvmpipe",
                    "softpipe",
                    "swrast",
                    "software rasterizer",
                    "swiftshader"
                ]
                .iter()
                .any(|software| renderer_lower.contains(software)),
                "hardware mode selected a software renderer: {renderer}"
            );
        }
        for (key, actual) in [
            ("LIMUX_EXPECT_GL_VENDOR", vendor.as_str()),
            ("LIMUX_EXPECT_GL_RENDERER", renderer.as_str()),
        ] {
            if let Ok(expected) = std::env::var(key) {
                assert!(
                    !expected.is_empty()
                        && actual
                            .to_ascii_lowercase()
                            .contains(&expected.to_ascii_lowercase()),
                    "{key}: expected {expected:?}, got {actual:?}"
                );
            }
        }
    }

    #[test]
    fn physical_size_matches_logical_allocation_times_scale_factor() {
        assert_eq!(
            physical_size_for_allocation(1280, 720, 1),
            Some((1280, 720, 1))
        );
        assert_eq!(
            physical_size_for_allocation(1280, 720, 2),
            Some((2560, 1440, 2))
        );
        assert_eq!(
            physical_size_for_allocation(640, 480, 3),
            Some((1920, 1440, 3))
        );
    }

    #[test]
    fn display_realize_state_suppresses_a_second_realize() {
        let state = DisplayRealizeState::default();
        assert!(state.begin_realize());
        assert!(!state.begin_realize());
        assert!(!state.begin_realize());
    }

    #[test]
    fn display_realize_state_forwards_every_paired_transition() {
        let state = DisplayRealizeState::default();
        for _ in 0..3 {
            assert!(state.begin_realize());
            assert!(state.begin_unrealize());
        }
    }

    #[test]
    fn display_realize_state_suppresses_unrealize_when_not_realized() {
        let state = DisplayRealizeState::default();
        assert!(!state.begin_unrealize());
        state.begin_realize();
        assert!(state.begin_unrealize());
        assert!(!state.begin_unrealize());
    }

    #[test]
    fn display_realize_state_adopts_a_freshly_created_surface() {
        let state = DisplayRealizeState::default();
        state.adopt_realized();
        assert!(!state.begin_realize());
        assert!(state.begin_unrealize());
    }

    #[test]
    fn physical_size_rejects_invalid_allocation_or_scale() {
        assert_eq!(physical_size_for_allocation(0, 720, 2), None);
        assert_eq!(physical_size_for_allocation(1280, 0, 2), None);
        assert_eq!(physical_size_for_allocation(1280, 720, 0), None);
        assert_eq!(physical_size_for_allocation(-1, 720, 2), None);
        assert_eq!(physical_size_for_allocation(1280, -1, 2), None);
        assert_eq!(physical_size_for_allocation(1280, 720, -1), None);
    }

    #[test]
    fn maps_dark_mode_to_ghostty_color_scheme() {
        assert_eq!(
            ghostty_color_scheme_for_dark_mode(true),
            GHOSTTY_COLOR_SCHEME_DARK
        );
        assert_eq!(
            ghostty_color_scheme_for_dark_mode(false),
            GHOSTTY_COLOR_SCHEME_LIGHT
        );
    }

    #[test]
    fn maps_ghostty_mouse_shapes_to_gtk_cursor_names() {
        let cases = [
            (GHOSTTY_MOUSE_SHAPE_DEFAULT, "default"),
            (GHOSTTY_MOUSE_SHAPE_CONTEXT_MENU, "context-menu"),
            (GHOSTTY_MOUSE_SHAPE_HELP, "help"),
            (GHOSTTY_MOUSE_SHAPE_POINTER, "pointer"),
            (GHOSTTY_MOUSE_SHAPE_PROGRESS, "progress"),
            (GHOSTTY_MOUSE_SHAPE_WAIT, "wait"),
            (GHOSTTY_MOUSE_SHAPE_CELL, "cell"),
            (GHOSTTY_MOUSE_SHAPE_CROSSHAIR, "crosshair"),
            (GHOSTTY_MOUSE_SHAPE_TEXT, "text"),
            (GHOSTTY_MOUSE_SHAPE_VERTICAL_TEXT, "vertical-text"),
            (GHOSTTY_MOUSE_SHAPE_ALIAS, "alias"),
            (GHOSTTY_MOUSE_SHAPE_COPY, "copy"),
            (GHOSTTY_MOUSE_SHAPE_MOVE, "move"),
            (GHOSTTY_MOUSE_SHAPE_NO_DROP, "no-drop"),
            (GHOSTTY_MOUSE_SHAPE_NOT_ALLOWED, "not-allowed"),
            (GHOSTTY_MOUSE_SHAPE_GRAB, "grab"),
            (GHOSTTY_MOUSE_SHAPE_GRABBING, "grabbing"),
            (GHOSTTY_MOUSE_SHAPE_ALL_SCROLL, "all-scroll"),
            (GHOSTTY_MOUSE_SHAPE_COL_RESIZE, "col-resize"),
            (GHOSTTY_MOUSE_SHAPE_ROW_RESIZE, "row-resize"),
            (GHOSTTY_MOUSE_SHAPE_N_RESIZE, "n-resize"),
            (GHOSTTY_MOUSE_SHAPE_E_RESIZE, "e-resize"),
            (GHOSTTY_MOUSE_SHAPE_S_RESIZE, "s-resize"),
            (GHOSTTY_MOUSE_SHAPE_W_RESIZE, "w-resize"),
            (GHOSTTY_MOUSE_SHAPE_NE_RESIZE, "ne-resize"),
            (GHOSTTY_MOUSE_SHAPE_NW_RESIZE, "nw-resize"),
            (GHOSTTY_MOUSE_SHAPE_SE_RESIZE, "se-resize"),
            (GHOSTTY_MOUSE_SHAPE_SW_RESIZE, "sw-resize"),
            (GHOSTTY_MOUSE_SHAPE_EW_RESIZE, "ew-resize"),
            (GHOSTTY_MOUSE_SHAPE_NS_RESIZE, "ns-resize"),
            (GHOSTTY_MOUSE_SHAPE_NESW_RESIZE, "nesw-resize"),
            (GHOSTTY_MOUSE_SHAPE_NWSE_RESIZE, "nwse-resize"),
            (GHOSTTY_MOUSE_SHAPE_ZOOM_IN, "zoom-in"),
            (GHOSTTY_MOUSE_SHAPE_ZOOM_OUT, "zoom-out"),
        ];

        for (shape, expected) in cases {
            assert_eq!(gtk_cursor_name_for_ghostty_shape(shape), expected);
        }
        assert_eq!(gtk_cursor_name_for_ghostty_shape(c_int::MAX), "default");
    }

    #[test]
    fn mouse_visibility_restores_latest_shape_and_treats_unknown_as_visible() {
        let state = MouseCursorState::default()
            .update_shape(GHOSTTY_MOUSE_SHAPE_POINTER)
            .update_visibility(GHOSTTY_MOUSE_HIDDEN);
        assert_eq!(state.gtk_cursor_name(), "none");

        let state = state
            .update_shape(GHOSTTY_MOUSE_SHAPE_WAIT)
            .update_visibility(GHOSTTY_MOUSE_VISIBLE);
        assert_eq!(state.gtk_cursor_name(), "wait");

        let state = state.update_visibility(c_int::MAX);
        assert!(state.visible);
        assert_eq!(state.gtk_cursor_name(), "wait");
    }

    #[test]
    fn surface_generation_rejects_queued_cursor_update_after_address_reuse() {
        let mut registry = SurfaceIdentityRegistry::default();
        let surface_key = 0x1234;
        let original = registry.register(surface_key);
        let queued_update = registry.current(surface_key).unwrap();

        registry.unregister(original);
        let replacement = registry.register(surface_key);

        assert_eq!(queued_update.surface_key, replacement.surface_key);
        assert_ne!(queued_update.generation, replacement.generation);
        assert!(!registry.is_current(queued_update));
        assert!(registry.is_current(replacement));
    }

    #[test]
    fn fallback_unshifted_codepoint_maps_shifted_symbols() {
        assert_eq!(
            fallback_unshifted_codepoint(gtk::gdk::Key::exclam),
            '1' as u32
        );
        assert_eq!(
            fallback_unshifted_codepoint(gtk::gdk::Key::plus),
            '=' as u32
        );
        assert_eq!(
            fallback_unshifted_codepoint(gtk::gdk::Key::underscore),
            '-' as u32
        );
        assert_eq!(fallback_unshifted_codepoint(gtk::gdk::Key::A), 'a' as u32);
    }

    #[test]
    fn key_translation_honors_layout_remaps() {
        // Caps Lock and letter keycodes with the keyvals that layouts such as
        // Colemak (Caps Lock as BackSpace) and Neo (arrow layer) give them.
        for (keyval, physical, key) in [
            (gtk::gdk::Key::Escape, 66, GHOSTTY_KEY_ESCAPE),
            (gtk::gdk::Key::Caps_Lock, 9, GHOSTTY_KEY_CAPS_LOCK),
            (gtk::gdk::Key::BackSpace, 66, GHOSTTY_KEY_BACKSPACE),
            (gtk::gdk::Key::Control_L, 66, GHOSTTY_KEY_CONTROL_LEFT),
            (gtk::gdk::Key::Left, 39, GHOSTTY_KEY_ARROW_LEFT),
            (gtk::gdk::Key::a, 38, GHOSTTY_KEY_UNIDENTIFIED),
        ] {
            let event = translate_key_event(
                GHOSTTY_ACTION_PRESS,
                None,
                None,
                keyval,
                physical,
                gtk::gdk::ModifierType::empty(),
            );
            assert_eq!(event.resolved_key, key, "{keyval:?}");
        }
    }

    #[test]
    fn modifier_keys_report_the_state_after_their_own_event() {
        use gtk::gdk::{Key, ModifierType};

        for (keyval, mask, bit) in [
            (Key::Shift_L, ModifierType::SHIFT_MASK, GHOSTTY_MODS_SHIFT),
            (
                Key::Control_R,
                ModifierType::CONTROL_MASK,
                GHOSTTY_MODS_CTRL,
            ),
            (Key::Alt_L, ModifierType::ALT_MASK, GHOSTTY_MODS_ALT),
            (Key::Super_L, ModifierType::SUPER_MASK, GHOSTTY_MODS_SUPER),
        ] {
            let mods = |action, modifier| {
                translate_key_event(action, None, None, keyval, 0, modifier)
                    .input
                    .mods
            };
            assert_eq!(mods(GHOSTTY_ACTION_PRESS, ModifierType::empty()), bit);
            assert_eq!(mods(GHOSTTY_ACTION_RELEASE, mask), GHOSTTY_MODS_NONE);
        }
        // Another held modifier stays in the state.
        let press = translate_key_event(
            GHOSTTY_ACTION_PRESS,
            None,
            None,
            Key::Control_L,
            37,
            ModifierType::SHIFT_MASK,
        );
        assert_eq!(press.input.mods, GHOSTTY_MODS_SHIFT | GHOSTTY_MODS_CTRL);
    }

    #[test]
    #[ignore = "requires a graphical display and Ghostty resources"]
    fn keys_without_a_limux_action_reach_the_program() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("ghostty");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config"),
            "keybind = ctrl+shift+p=text:user-keybind\n",
        )
        .unwrap();
        std::env::set_var("XDG_CONFIG_HOME", temp.path());
        crate::prepare_ghostty_runtime();
        gtk::init().expect("GTK display required");
        init_ghostty();

        let terminal = create_terminal(
            Some("/tmp"),
            TerminalOptions {
                startup_command: Some(
                    "/bin/sh -c 'stty raw -echo; printf READY; exec cat -v'".to_string(),
                ),
                ..TerminalOptions::default()
            },
            TerminalCallbacks::disconnected(),
        );
        let window = gtk::Window::builder()
            .default_width(800)
            .default_height(400)
            .child(&terminal.root)
            .build();
        window.present();
        let handle = &terminal.handle;
        let screen = || {
            handle
                .read_viewport_text()
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let wait_for = |expected: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while screen() != expected {
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected {expected:?}, the program received {:?}",
                    screen()
                );
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait_for("READY");

        // Caps Lock remapped to BackSpace.
        let surface = handle.surface_cell.borrow().unwrap();
        let press = |keyval, keycode| {
            let event = translate_key_event(
                GHOSTTY_ACTION_PRESS,
                None,
                None,
                keyval,
                keycode,
                gtk::gdk::ModifierType::empty(),
            );
            unsafe { ghostty_surface_key_with_key(surface, event.input, event.resolved_key) };
        };
        press(gtk::gdk::Key::BackSpace, 66);
        wait_for("READY^?");
        press(gtk::gdk::Key::Escape, 66);
        wait_for("READY^?^[");
        // A modifier or Caps Lock on its own sends nothing.
        press(gtk::gdk::Key::Caps_Lock, 9);
        for keyval in [
            gtk::gdk::Key::Alt_L,
            gtk::gdk::Key::Control_L,
            gtk::gdk::Key::Shift_L,
            gtk::gdk::Key::Super_L,
        ] {
            press(keyval, 0);
        }
        // Ghostty binds this one by default, to an action Limux does not have.
        assert!(handle.send_key("<Ctrl>Return"));
        wait_for("READY^?^[^[[27;5;13~");
        // The user's keybind for another such default still applies.
        assert!(handle.send_key("<Ctrl><Shift>p"));
        wait_for("READY^?^[^[[27;5;13~user-keybind");

        handle.shutdown();
        window.close();
    }

    #[test]
    fn keypad_navigation_keeps_keypad_identity() {
        let modifiers = gtk::gdk::ModifierType::empty();
        for (keyval, physical, key) in [
            (gtk::gdk::Key::KP_Home, 79, GHOSTTY_KEY_NUMPAD_HOME),
            (gtk::gdk::Key::KP_Up, 80, GHOSTTY_KEY_NUMPAD_UP),
            (gtk::gdk::Key::KP_Page_Up, 81, GHOSTTY_KEY_NUMPAD_PAGE_UP),
            (gtk::gdk::Key::KP_Left, 83, GHOSTTY_KEY_NUMPAD_LEFT),
            (gtk::gdk::Key::KP_Begin, 84, GHOSTTY_KEY_NUMPAD_BEGIN),
            (gtk::gdk::Key::KP_Right, 85, GHOSTTY_KEY_NUMPAD_RIGHT),
            (gtk::gdk::Key::KP_End, 87, GHOSTTY_KEY_NUMPAD_END),
            (gtk::gdk::Key::KP_Down, 88, GHOSTTY_KEY_NUMPAD_DOWN),
            (
                gtk::gdk::Key::KP_Page_Down,
                89,
                GHOSTTY_KEY_NUMPAD_PAGE_DOWN,
            ),
            (gtk::gdk::Key::KP_Insert, 90, GHOSTTY_KEY_NUMPAD_INSERT),
            (gtk::gdk::Key::KP_Delete, 91, GHOSTTY_KEY_NUMPAD_DELETE),
        ] {
            let event = translate_key_event(
                GHOSTTY_ACTION_PRESS,
                None,
                None,
                keyval,
                physical,
                modifiers,
            );
            assert_eq!(event.input.keycode, physical, "{keyval:?}");
            assert_eq!(event.resolved_key, key, "{keyval:?}");
        }

        let digit = translate_key_event(
            GHOSTTY_ACTION_PRESS,
            None,
            None,
            gtk::gdk::Key::KP_1,
            87,
            modifiers,
        );
        assert_eq!(digit.input.keycode, 87);
        assert_eq!(digit.resolved_key, GHOSTTY_KEY_NUMPAD_1);

        let regular_end = translate_key_event(
            GHOSTTY_ACTION_PRESS,
            None,
            None,
            gtk::gdk::Key::End,
            115,
            modifiers,
        );
        assert_eq!(regular_end.input.keycode, 115);
        assert_eq!(regular_end.resolved_key, GHOSTTY_KEY_END);
    }

    #[test]
    fn terminal_search_action_formats_queries_for_ghostty() {
        assert_eq!(terminal_search_action(""), "search:");
        assert_eq!(terminal_search_action("needle"), "search:needle");
        assert_eq!(terminal_search_action("two words"), "search:two words");
    }

    #[test]
    fn open_url_action_uses_explicit_byte_len() {
        let url = b"https://example.com/path?x=1";
        let action = ghostty_action_open_url_s {
            kind: 0,
            url: url.as_ptr().cast(),
            len: url.len(),
        };

        assert_eq!(
            ghostty_open_url_to_string(action).as_deref(),
            Some("https://example.com/path?x=1")
        );
    }

    #[test]
    fn open_url_action_rejects_empty_payload() {
        let action = ghostty_action_open_url_s {
            kind: 0,
            url: ptr::null(),
            len: 0,
        };

        assert_eq!(ghostty_open_url_to_string(action), None);
    }

    #[test]
    fn key_event_text_preserves_printable_chords() {
        let ctrl_shift_h = key_event_text(gtk::gdk::Key::H).and_then(|s| s.into_string().ok());
        let alt_shift_gt =
            key_event_text(gtk::gdk::Key::greater).and_then(|s| s.into_string().ok());

        assert_eq!(ctrl_shift_h.as_deref(), Some("H"));
        assert_eq!(alt_shift_gt.as_deref(), Some(">"));
        assert!(key_event_text(gtk::gdk::Key::BackSpace).is_none());
    }

    /// The contract `send-key` depends on, in one place.
    ///
    /// A socket-injected key needs BOTH the hardware keycode and, for printable
    /// input, the text field. Supplying only one drops the key silently:
    ///
    ///   * keycode only -> `send-key a` returns OK and writes nothing.
    ///   * text only    -> Enter/arrows/ctrl-chords cannot be encoded at all.
    ///
    /// `key_event_text` is what decides which keys carry text, so pin its behaviour
    /// for each of the three classes.
    #[test]
    fn send_key_text_is_supplied_for_printables_and_withheld_from_control_keys() {
        // Printable: ghostty writes these from the text field.
        for (key, expected) in [
            (gtk::gdk::Key::a, "a"),
            (gtk::gdk::Key::A, "A"),
            (gtk::gdk::Key::_1, "1"),
            (gtk::gdk::Key::space, " "),
        ] {
            let text = key_event_text(key).and_then(|s| s.into_string().ok());
            assert_eq!(
                text.as_deref(),
                Some(expected),
                "printable key must carry text or it is dropped"
            );
        }

        // Control keys: text must be WITHHELD so ghostty encodes them from the
        // key + mods. Writing "\r" as literal text instead of letting ghostty encode
        // Return is how you break the kitty keyboard protocol.
        for key in [
            gtk::gdk::Key::Return,
            gtk::gdk::Key::Tab,
            gtk::gdk::Key::Escape,
            gtk::gdk::Key::BackSpace,
        ] {
            assert!(
                key_event_text(key).is_none(),
                "{key:?} must be encoded by ghostty, not written as literal text"
            );
        }

        // Non-textual keys have no unicode at all.
        assert!(key_event_text(gtk::gdk::Key::Up).is_none());
        assert!(key_event_text(gtk::gdk::Key::F1).is_none());

        // Multibyte UTF-8 characters fit in the stack buffer without allocation.
        assert_eq!(
            key_event_text(gtk::gdk::Key::EuroSign)
                .and_then(|s| s.into_string().ok())
                .as_deref(),
            Some("€")
        );
    }

    #[test]
    fn encode_terminal_scroll_distinguishes_surface_precision_and_discrete_modes() {
        // Discrete mouse wheel passes negated ticks with scroll_mods = 0 (not precision).
        assert_eq!(
            encode_terminal_scroll(0.0, 1.0, 2, gtk::gdk::ScrollUnit::Wheel, false),
            (-0.0, -1.0, 0)
        );
        assert_eq!(
            encode_terminal_scroll(-2.0, 3.0, 1, gtk::gdk::ScrollUnit::Wheel, false),
            (2.0, -3.0, 0)
        );

        // GTK 4.8+ Wayland surface-unit touchpad deltas are already in logical pixels:
        // scale 1x by scale_factor (no 10x overscaling) with precision bit set (1).
        assert_eq!(
            encode_terminal_scroll(4.0, -20.0, 2, gtk::gdk::ScrollUnit::Surface, true),
            (-8.0, 40.0, 1)
        );
        assert_eq!(
            encode_terminal_scroll(0.0, 12.0, 0, gtk::gdk::ScrollUnit::Surface, false),
            (-0.0, -12.0, 1)
        );

        // X11 smooth touchpad scroll (Wheel unit with scroll_begin active) applies * 10.0.
        assert_eq!(
            encode_terminal_scroll(0.5, -1.5, 2, gtk::gdk::ScrollUnit::Wheel, true),
            (-10.0, 30.0, 1)
        );
    }

    #[test]
    fn scrollbar_metrics_deduplicate_unchanged_updates() {
        let cache = Cell::new(None);
        let initial = ScrollbarMetrics {
            total: 200,
            offset: 160,
            len: 40,
            visible: true,
        };
        assert!(should_update_scrollbar_metrics(&cache, initial));
        assert!(!should_update_scrollbar_metrics(&cache, initial));

        let scrolled = ScrollbarMetrics {
            offset: 120,
            ..initial
        };
        assert!(should_update_scrollbar_metrics(&cache, scrolled));
        assert!(!should_update_scrollbar_metrics(&cache, scrolled));

        let hidden = ScrollbarMetrics {
            visible: false,
            ..scrolled
        };
        assert!(should_update_scrollbar_metrics(&cache, hidden));
    }

    #[test]
    fn motion_coalescer_uses_physical_pixel_threshold_and_overwrites_pending() {
        let coalescer = MotionCoalescer::default();
        assert!(coalescer.queue(10.1, 20.2, GHOSTTY_MODS_NONE, 1.0));
        assert!(coalescer.queue(15.4, 25.6, GHOSTTY_MODS_CTRL, 1.0));
        assert_eq!(
            coalescer.pending.get(),
            Some((15.4, 25.6, GHOSTTY_MODS_CTRL))
        );

        coalescer.record_sent(15.4, 25.6, GHOSTTY_MODS_CTRL);
        assert_eq!(coalescer.pending.get(), None);
        // Sub-physical-pixel move with unchanged modifiers is deduplicated at 1x.
        assert!(!coalescer.queue(15.8, 25.9, GHOSTTY_MODS_CTRL, 1.0));
        // At 2x HiDPI, 0.5 logical px is 1.0 physical px and must be queued.
        assert!(coalescer.queue(15.9, 25.6, GHOSTTY_MODS_CTRL, 2.0));
        coalescer.record_sent(9.6, 20.0, GHOSTTY_MODS_NONE);
        // Crossing 1.0 physical px at 1x must be queued even near a cell boundary.
        assert!(coalescer.queue(10.6, 20.0, GHOSTTY_MODS_NONE, 1.0));
        coalescer.record_sent(15.4, 25.6, GHOSTTY_MODS_CTRL);
        // Different modifier re-queues even at identical coordinates.
        assert!(coalescer.queue(15.4, 25.6, GHOSTTY_MODS_NONE, 1.0));
        coalescer.clear();
        assert_eq!(coalescer.pending.get(), None);
        assert_eq!(coalescer.last_sent.get(), None);
    }

    #[test]
    fn pointer_leave_is_suppressed_while_mouse_button_is_held() {
        assert!(should_send_pointer_leave(gtk::gdk::ModifierType::empty()));
        assert!(should_send_pointer_leave(
            gtk::gdk::ModifierType::CONTROL_MASK
        ));
        assert!(!should_send_pointer_leave(
            gtk::gdk::ModifierType::BUTTON1_MASK
        ));
        assert!(!should_send_pointer_leave(
            gtk::gdk::ModifierType::BUTTON2_MASK | gtk::gdk::ModifierType::SHIFT_MASK
        ));
        assert!(!should_send_pointer_leave(
            gtk::gdk::ModifierType::BUTTON3_MASK
        ));
    }

    #[test]
    fn display_size_change_detects_initial_size_and_scale_only_transitions() {
        assert_eq!(display_size_change(None, (800, 600, 1)), (true, true));
        assert_eq!(
            display_size_change(Some((800, 600, 1)), (800, 600, 1)),
            (false, false)
        );
        assert_eq!(
            display_size_change(Some((800, 600, 1)), (900, 600, 1)),
            (false, true)
        );
        assert_eq!(
            display_size_change(Some((1600, 1200, 1)), (1600, 1200, 2)),
            (true, false)
        );
    }

    #[test]
    fn mouse_cursor_transition_deduplicates_and_restores_shape_after_hide() {
        let initial = MouseCursorState::default();
        // Same shape is a complete no-op.
        assert_eq!(
            mouse_cursor_transition(initial, MouseCursorUpdate::Shape(GHOSTTY_MOUSE_SHAPE_TEXT)),
            None
        );
        // Hide transitions GTK cursor to "none".
        let (hidden, gtk_changed) =
            mouse_cursor_transition(initial, MouseCursorUpdate::Visibility(GHOSTTY_MOUSE_HIDDEN))
                .expect("hide should change state");
        assert!(gtk_changed);
        assert_eq!(hidden.gtk_cursor_name(), "none");

        // Changing shape while hidden records the new shape without touching GTK.
        let (hidden_pointer, gtk_changed) = mouse_cursor_transition(
            hidden,
            MouseCursorUpdate::Shape(GHOSTTY_MOUSE_SHAPE_POINTER),
        )
        .expect("shape while hidden should update stored state");
        assert!(!gtk_changed);
        assert_eq!(hidden_pointer.gtk_cursor_name(), "none");

        // Unhiding restores the updated pointer shape.
        let (visible_pointer, gtk_changed) = mouse_cursor_transition(
            hidden_pointer,
            MouseCursorUpdate::Visibility(GHOSTTY_MOUSE_VISIBLE),
        )
        .expect("unhide should change state");
        assert!(gtk_changed);
        assert_eq!(visible_pointer.gtk_cursor_name(), "pointer");

        // Distinct Ghostty shapes mapping to the same GTK cursor name skip GTK update.
        let (default_state, gtk_changed) = mouse_cursor_transition(
            visible_pointer,
            MouseCursorUpdate::Shape(GHOSTTY_MOUSE_SHAPE_DEFAULT),
        )
        .expect("switch to default");
        assert!(gtk_changed);
        let (unknown_state, gtk_changed) =
            mouse_cursor_transition(default_state, MouseCursorUpdate::Shape(9999))
                .expect("distinct raw shape updates stored state");
        assert!(!gtk_changed);
        assert_eq!(unknown_state.gtk_cursor_name(), "default");
    }

    #[test]
    fn layout_animation_guards_track_overlapping_animations() {
        assert!(!layout_animation_active());
        let first = begin_layout_animation();
        assert!(layout_animation_active());
        let second = begin_layout_animation();
        assert!(layout_animation_active());
        drop(first);
        assert!(layout_animation_active());
        drop(second);
        assert!(!layout_animation_active());
    }

    #[test]
    fn link_popover_anchor_point_applies_y_gap_with_saturation() {
        assert_eq!(
            link_popover_anchor_point(42.9, 50.4),
            (42, 50 - LINK_PREVIEW_CURSOR_Y_GAP)
        );
        assert_eq!(
            link_popover_anchor_point(0.0, f64::from(i32::MIN)),
            (0, i32::MIN)
        );
    }

    #[test]
    fn shell_escape_preserves_simple_paths() {
        assert_eq!(
            shell_escape_bytes(b"/home/user/file.txt"),
            b"/home/user/file.txt"
        );
        assert_eq!(shell_escape_bytes(b"/tmp/a-b_c.rs"), b"/tmp/a-b_c.rs");
    }

    #[test]
    fn shell_escape_quotes_paths_with_spaces() {
        assert_eq!(
            shell_escape_bytes(b"/home/user/my file.txt"),
            b"'/home/user/my file.txt'"
        );
    }

    #[test]
    fn shell_escape_handles_single_quotes() {
        assert_eq!(
            shell_escape_bytes(b"/tmp/it's a file"),
            b"'/tmp/it'\\''s a file'"
        );
    }

    #[test]
    fn shell_escape_preserves_non_utf8_bytes() {
        let path = b"/home/user/\xff\xfefile.txt";
        assert_eq!(
            shell_escape_bytes(path),
            b"$'/home/user/\\xFF\\xFEfile.txt'"
        );
    }

    #[test]
    fn shell_escape_hex_escapes_terminal_control_bytes() {
        let path = b"/tmp/line\nbreak\tand\x03escape\x1b";
        assert_eq!(
            shell_escape_bytes(path),
            b"$'/tmp/line\\nbreak\\tand\\x03escape\\e'"
        );
    }

    #[test]
    fn clipboard_formats_include_text_rejects_image_clipboards() {
        assert!(clipboard_formats_include_text(
            true,
            ["text/plain", "text/plain;charset=utf-8"]
        ));
        assert!(clipboard_formats_include_image(["image/png", "text/plain"]));
    }

    #[test]
    fn clipboard_read_text_defaults_to_empty_when_missing() {
        let text = clipboard_read_text_cstring(None);

        assert_eq!(text.to_bytes_with_nul(), b"\0");
    }

    #[test]
    fn clipboard_read_text_strips_nul_bytes() {
        let text = clipboard_read_text_cstring(Some("a\0b\0c"));

        assert_eq!(text.to_bytes(), b"abc");
    }

    #[test]
    fn clipboard_completion_text_replaces_null_with_empty_cstr() {
        let text = clipboard_completion_text_ptr(ptr::null());
        let text = unsafe { std::ffi::CStr::from_ptr(text) };

        assert_eq!(text.to_bytes(), b"");
    }

    #[test]
    fn clipboard_completion_text_keeps_non_null_ptr() {
        let text = CString::new("clipboard").unwrap();

        assert_eq!(clipboard_completion_text_ptr(text.as_ptr()), text.as_ptr());
    }

    #[test]
    fn clipboard_write_policy_can_disable_selection_to_regular_clipboard() {
        assert_eq!(
            clipboard_write_policy(GHOSTTY_CLIPBOARD_SELECTION, false),
            ClipboardWritePolicy {
                write_clipboard: false,
                write_primary: true,
                show_toast: false,
            }
        );
        assert_eq!(
            clipboard_write_policy(GHOSTTY_CLIPBOARD_SELECTION, true),
            ClipboardWritePolicy {
                write_clipboard: true,
                write_primary: true,
                show_toast: true,
            }
        );
        assert_eq!(
            clipboard_write_policy(GHOSTTY_CLIPBOARD_STANDARD, false),
            ClipboardWritePolicy {
                write_clipboard: true,
                write_primary: true,
                show_toast: true,
            }
        );
        for copy_selection in [false, true] {
            assert_eq!(
                clipboard_write_policy(GHOSTTY_CLIPBOARD_PRIMARY, copy_selection),
                ClipboardWritePolicy {
                    write_clipboard: false,
                    write_primary: true,
                    show_toast: false,
                }
            );
        }
    }

    #[test]
    fn notification_text_drops_only_a_split_last_character() {
        let text = "x".to_string() + &"完了".repeat(50);
        // 255 bytes is the limit of a notification body in Ghostty.
        assert!(std::str::from_utf8(&text.as_bytes()[..255]).is_err());
        assert_eq!(notification_text(&text.as_bytes()[..255]), &text[..253]);
        assert_eq!(notification_text("完了".as_bytes()), "完了");
        assert_eq!(notification_text(b"caf\xe9 done"), "caf\u{fffd} done");
        assert_eq!(notification_text(b""), "");
    }

    #[test]
    fn pwd_reports_without_a_usable_path_are_ignored() {
        assert_eq!(
            reported_pwd("/home/ユーザー".as_bytes()),
            Some("/home/ユーザー")
        );
        assert_eq!(reported_pwd(b""), None);
        assert_eq!(reported_pwd(b"/tmp/\xff"), None);
    }

    #[test]
    fn shell_escape_joins_multiple_paths_for_terminal_drop() {
        let text = shell_escape_joined_bytes([
            b"/tmp/plain".as_slice(),
            b"/tmp/space name".as_slice(),
            b"/tmp/it's".as_slice(),
            b"/tmp/\xff\xfe".as_slice(),
            b"/tmp/line\nbreak".as_slice(),
        ])
        .expect("drop payload must be NUL-free");

        assert_eq!(
            text.as_bytes(),
            b"/tmp/plain '/tmp/space name' '/tmp/it'\\''s' $'/tmp/\\xFF\\xFE' $'/tmp/line\\nbreak'"
        );
    }

    #[test]
    fn dropped_paths_are_one_argument_each_in_a_posix_shell() {
        let paths = [
            "/tmp/plain",
            "/tmp/space name",
            "/tmp/it's",
            "/tmp/$HOME `id` !! * \"q\" \\ ~",
            "/tmp/完了 é",
        ];
        let text = shell_escape_joined_bytes(paths).unwrap();
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf '%s\\0' {}", text.to_str().unwrap()))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            paths.map(|path| format!("{path}\0")).concat()
        );
    }

    #[test]
    fn shell_escape_joined_bytes_rejects_empty_input() {
        assert!(shell_escape_joined_bytes(std::iter::empty::<&[u8]>()).is_none());
    }

    #[test]
    fn tail_lines_bytes_and_bounded_scrollback_tail_handle_boundaries() {
        assert_eq!(tail_lines_bytes(b"", 5), b"");
        assert_eq!(tail_lines_bytes(b"alpha\nbeta\ngamma\n", 0), b"");
        assert_eq!(
            tail_lines_bytes(b"alpha\nbeta\ngamma\n", 2),
            b"beta\ngamma\n"
        );
        assert_eq!(tail_lines_bytes(b"alpha\nbeta\ngamma", 2), b"beta\ngamma");
        assert_eq!(tail_lines_bytes(b"alpha\nbeta", 10), b"alpha\nbeta");
        assert_eq!(tail_lines_bytes(b"\n", 1), b"\n");
        assert_eq!(tail_lines_bytes(b"a\n\n", 1), b"\n");

        // At top_y == 0, any line count is complete.
        assert_eq!(
            bounded_scrollback_tail_bytes(b"only-one-line", 0, 5),
            Some(b"only-one-line".as_slice())
        );
        // At top_y > 0, the first line may be a wrapped tail fragment and must
        // not count toward the requested logical line count.
        assert_eq!(
            bounded_scrollback_tail_bytes(b"wrapped-tail\nline1\n", 10, 2),
            None
        );
        assert_eq!(
            bounded_scrollback_tail_bytes(b"wrapped-tail\nline1\nline2\n", 10, 2),
            Some(b"line1\nline2\n".as_slice())
        );
        assert_eq!(
            bounded_scrollback_tail_bytes(b"giant-wrapped-line-without-newline", 10, 1),
            None
        );
    }

    #[test]
    fn should_coalesce_scrollbar_update_only_for_bottom_pinned_stream_growth() {
        let bottom_100 = ScrollbarMetrics {
            total: 100,
            offset: 60,
            len: 40,
            visible: true,
        };
        let bottom_105 = ScrollbarMetrics {
            total: 105,
            offset: 65,
            len: 40,
            visible: true,
        };
        let scrolled_up = ScrollbarMetrics {
            total: 105,
            offset: 50,
            len: 40,
            visible: true,
        };
        let resized = ScrollbarMetrics {
            total: 105,
            offset: 55,
            len: 50,
            visible: true,
        };
        let hidden = ScrollbarMetrics {
            total: 40,
            offset: 0,
            len: 40,
            visible: false,
        };

        assert!(!should_coalesce_scrollbar_update(None, bottom_100));
        assert!(should_coalesce_scrollbar_update(
            Some(bottom_100),
            bottom_105
        ));
        assert!(!should_coalesce_scrollbar_update(
            Some(bottom_100),
            scrolled_up
        ));
        assert!(!should_coalesce_scrollbar_update(
            Some(scrolled_up),
            bottom_105
        ));
        assert!(!should_coalesce_scrollbar_update(Some(bottom_100), resized));
        assert!(!should_coalesce_scrollbar_update(Some(hidden), bottom_100));
    }

    #[test]
    fn autostart_shell_kind_handles_empty_serialized_command_and_explicit_shells() {
        // An empty serialized `command = ` (before or without explicit command)
        // must fall back to the default shell rather than disabling autostart.
        let empty_cmd = decode_autostart_shell_kind(autostart_shell_kind_from_contents(Some(
            "command = \ninitial-command = \n",
        )));
        assert!(
            empty_cmd.is_some(),
            "empty serialized command must not disable workspace autostart"
        );
        assert_eq!(
            decode_autostart_shell_kind(autostart_shell_kind_from_contents(Some(
                "command = /usr/bin/fish\n"
            ))),
            Some(crate::ghostty_config::AutostartShellKind::Fish)
        );
        assert_eq!(
            decode_autostart_shell_kind(autostart_shell_kind_from_contents(Some(
                "command = /usr/bin/top\n"
            ))),
            None
        );
    }

    #[test]
    fn ghostty_config_sets_theme_detects_non_empty_and_cleared_themes() {
        assert!(!ghostty_config_sets_theme(None));
        assert!(!ghostty_config_sets_theme(Some("theme = \n")));
        assert!(!ghostty_config_sets_theme(Some("theme = \"\"\n")));
        assert!(ghostty_config_sets_theme(Some(
            "theme = Catppuccin Mocha\n"
        )));
        assert!(ghostty_config_sets_theme(Some(
            "theme = light:Catppuccin Latte,dark:Catppuccin Mocha\n"
        )));
        assert!(!ghostty_config_sets_theme(Some(
            "theme = Catppuccin Mocha\ntheme = \n"
        )));
    }

    #[test]
    fn preload_limux_ghostty_defaults_sets_epoll_and_lets_user_override() {
        ensure_ghostty_initialized();

        let resolve_backend = |user_cfg: Option<&str>| -> Option<String> {
            unsafe {
                let config = ghostty_config_new();
                preload_limux_ghostty_defaults(config);
                if let Some(cfg) = user_cfg {
                    ghostty_config_load_string(
                        config,
                        cfg.as_ptr().cast::<c_char>(),
                        cfg.len(),
                        c"/limux/test-user.ghostty".as_ptr(),
                    );
                }
                ghostty_config_finalize(config);
                let serialized = serialized_config(config);
                ghostty_config_free(config);
                serialized.and_then(|contents| {
                    crate::ghostty_config::read_ghostty_value(&contents, "async-backend")
                })
            }
        };

        assert_eq!(resolve_backend(None).as_deref(), Some("epoll"));
        assert_eq!(
            resolve_backend(Some("async-backend = io_uring\n")).as_deref(),
            Some("io_uring")
        );
        assert_eq!(
            resolve_backend(Some("async-backend = auto\n")).as_deref(),
            Some("auto")
        );
    }
}
