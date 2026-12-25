//! PaneWidget: a tabbed container with action icons in the tab bar.
//!
//! Layout: [tab1 x] [tab2 x] ... ←spacer→ [terminal] [browser] [split-h] [split-v] [close]
//!
//! All on one line. Tabs left-justified, icons right-justified.

use std::cell::{Cell, OnceCell, RefCell};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use gtk::glib;
#[allow(unused_imports)]
use gtk::prelude::*;
use gtk4 as gtk;
#[cfg(feature = "webkit")]
use webkit6::prelude::*;

use crate::app_config::{AppConfig, LinkOpenDestination};
use crate::keybind_editor;
use crate::layout_state::{
    new_tab_id, PaneState, RestorableAgentState, TabContentState, TabState as SavedTabState,
};
use crate::link_uri;
use crate::local_file_link::{self, LocalFileAction};
use crate::shortcut_config::{NormalizedShortcut, ResolvedShortcutConfig, ShortcutId};
use crate::tab_activity::TabActivity;
use crate::terminal::{self, LinkOpenRequest, TerminalCallbacks};

#[cfg(test)]
mod activity_tests;
mod drag_drop;
mod exit_hold;
#[cfg(test)]
mod ssh_reconnect_tests;
mod tab_header;
#[cfg(test)]
mod tab_overflow_tests;
use drag_drop::*;
#[cfg(test)]
pub(crate) use tab_header::find_tab_rename_entry;
use tab_header::*;

static NEXT_PANE_ID: AtomicU32 = AtomicU32::new(1);

fn next_pane_id() -> u32 {
    NEXT_PANE_ID.fetch_add(1, Ordering::Relaxed)
}

fn reserve_pane_id(id: u32) {
    let mut current = NEXT_PANE_ID.load(Ordering::Relaxed);
    while current <= id {
        match NEXT_PANE_ID.compare_exchange_weak(
            current,
            id.saturating_add(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(updated) => current = updated,
        }
    }
}

fn pane_id_for_initial_state(initial_state: Option<&PaneState>) -> u32 {
    if let Some(id) = initial_state
        .and_then(|state| state.pane_id)
        .filter(|id| *id > 0)
    {
        reserve_pane_id(id);
        return id;
    }
    next_pane_id()
}

type TabDragCallback = dyn Fn(bool);

thread_local! {
    static ACTIVE_TAB_DRAG: RefCell<Option<TabDragPayload>> = const { RefCell::new(None) };
    static TAB_DRAG_LISTENERS: RefCell<std::collections::HashMap<usize, Box<TabDragCallback>>> =
        RefCell::new(std::collections::HashMap::new());
    static TAB_DRAG_NEXT_ID: Cell<usize> = const { Cell::new(1) };
    static PANE_REGISTRY: RefCell<std::collections::HashMap<u32, std::rc::Weak<PaneInternals>>> =
        RefCell::new(std::collections::HashMap::new());
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TabDragPayload {
    pane_id: u32,
    tab_id: String,
}

impl TabDragPayload {
    fn new(pane_id: u32, tab_id: impl Into<String>) -> Self {
        Self {
            pane_id,
            tab_id: tab_id.into(),
        }
    }

    fn encode(&self) -> String {
        format!("{}:{}", self.pane_id, self.tab_id)
    }

    fn decode(raw: &str) -> Option<Self> {
        let (pane_id, tab_id) = raw.split_once(':')?;
        if tab_id.is_empty() {
            return None;
        }
        Some(Self::new(pane_id.parse::<u32>().ok()?, tab_id))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentDropZone {
    Center,
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneEmptyReason {
    ClosedLastTerminal,
    ClosedLastTab,
    MovedLastTabOut,
}

const HOST_ENTRY_CSS_CLASS: &str = "limux-host-entry";
const TAB_RENAME_ENTRY_CSS_CLASS: &str = "limux-tab-rename-entry";
const TAB_RENAME_ENTRY_CSS_CLASSES: [&str; 2] = [HOST_ENTRY_CSS_CLASS, TAB_RENAME_ENTRY_CSS_CLASS];
#[cfg(any(feature = "webkit", test))]
const BROWSER_URL_ENTRY_CSS_CLASS: &str = "limux-browser-url-entry";
#[cfg(any(feature = "webkit", test))]
const BROWSER_URL_ENTRY_CSS_CLASSES: [&str; 2] =
    [HOST_ENTRY_CSS_CLASS, BROWSER_URL_ENTRY_CSS_CLASS];
#[cfg(any(feature = "webkit", test))]
const BROWSER_SEARCH_ENTRY_CSS_CLASS: &str = "limux-browser-search-entry";
#[cfg(any(feature = "webkit", test))]
const BROWSER_SEARCH_ENTRY_CSS_CLASSES: [&str; 2] =
    [HOST_ENTRY_CSS_CLASS, BROWSER_SEARCH_ENTRY_CSS_CLASS];
#[cfg(feature = "webkit")]
const BROWSER_WEB_VIEW_CSS_CLASS: &str = "limux-browser-web-view";
pub(crate) const MIN_PANE_WIDTH: i32 = 260;
pub(crate) const MIN_PANE_HEIGHT: i32 = 160;

pub fn is_tab_dragging() -> bool {
    ACTIVE_TAB_DRAG.with(|value| value.borrow().is_some())
}

pub fn active_tab_drag() -> Option<(u32, String)> {
    ACTIVE_TAB_DRAG.with(|value| {
        value
            .borrow()
            .as_ref()
            .map(|payload| (payload.pane_id, payload.tab_id.clone()))
    })
}

pub fn on_tab_drag_change(callback: impl Fn(bool) + 'static) -> usize {
    TAB_DRAG_LISTENERS.with(|listeners| {
        let id = TAB_DRAG_NEXT_ID.with(|next| {
            let id = next.get();
            next.set(id + 1);
            id
        });
        listeners.borrow_mut().insert(id, Box::new(callback));
        id
    })
}

pub fn remove_tab_drag_listener(id: usize) {
    TAB_DRAG_LISTENERS.with(|listeners| {
        listeners.borrow_mut().remove(&id);
    });
}

fn set_tab_dragging(active: Option<TabDragPayload>) {
    let dragging = active.is_some();
    ACTIVE_TAB_DRAG.with(|value| *value.borrow_mut() = active);
    TAB_DRAG_LISTENERS.with(|listeners| {
        for callback in listeners.borrow().values() {
            callback(dragging);
        }
    });
}

fn register_pane(id: u32, internals: &Rc<PaneInternals>) {
    PANE_REGISTRY.with(|registry| {
        registry.borrow_mut().insert(id, Rc::downgrade(internals));
    });
}

fn unregister_pane(id: u32) {
    PANE_REGISTRY.with(|registry| {
        registry.borrow_mut().remove(&id);
    });
}

fn lookup_pane_internals(id: u32) -> Option<Rc<PaneInternals>> {
    PANE_REGISTRY.with(|registry| registry.borrow().get(&id)?.upgrade())
}

/// Global lookup for GUI operations such as moving panes between workspaces.
/// Workspace-scoped control commands must use [`pane_widget_for_root`].
pub fn find_pane_widget_by_id(pane_id: u32) -> Option<gtk::Widget> {
    lookup_pane_internals(pane_id).map(|internals| internals.pane_outer.clone().upcast())
}

pub fn retire_pane(pane_widget: &gtk::Widget) {
    let Some(outer) = pane_widget.downcast_ref::<gtk::Box>() else {
        return;
    };
    let internals = unsafe { outer.steal_data::<Rc<PaneInternals>>("limux-pane-internals") };
    if let Some(internals) = internals {
        // As in remove_tab: an open rename entry and the tab's label box hold
        // each other until the rename commits.
        commit_active_tab_rename(&internals.tab_state);
        let entries = {
            let mut tab_state = internals.tab_state.borrow_mut();
            tab_state.active_tab = None;
            tab_state.active_rename_tab = None;
            std::mem::take(&mut tab_state.tabs)
        };
        // Contents leave once a frame without the pane has painted: removing
        // them now would unrealize terminals the last frame still shows (see
        // `terminal::detach_after_repaint`). The pane is hidden rather than
        // each content: hiding a stack's visible child makes GtkStack map
        // another one. A content still in flight into this pane is in another
        // pane's stack, where the transfer takes it out after its own frame.
        let mut contents = Vec::with_capacity(entries.len());
        for entry in entries {
            entry.prepare_for_removal();
            internals.tab_strip.remove(&entry.tab_button);
            contents.push(entry.content);
        }
        let pane_widget: gtk::Widget = internals.pane_outer.clone().upcast();
        let stack = internals.content_stack.clone();
        crate::terminal::detach_after_repaint(&pane_widget, move || {
            for content in contents {
                if content.parent().as_ref() == Some(stack.upcast_ref()) {
                    stack.remove(&content);
                }
            }
        });
        unregister_pane(internals.pane_id);
    }
}

pub fn set_workspace_dragging_all(active: bool) {
    PANE_REGISTRY.with(|registry| {
        for weak in registry.borrow().values() {
            if let Some(internals) = weak.upgrade() {
                internals.workspace_dragging.set(active);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

type PaneSplitCallback = dyn Fn(&gtk::Widget, gtk::Orientation);
type PaneWidgetCallback = dyn Fn(&gtk::Widget);
type PaneSignalCallback = dyn Fn();
type PaneBellCallback = dyn Fn(bool, u32, &str);
type PanePathCallback = dyn Fn(&str);
type PaneDesktopNotificationCallback = dyn Fn(&str, &str, bool, u32, &str);
type PaneEmptyCallback = dyn Fn(&gtk::Widget, PaneEmptyReason);
/// A terminal process ended while nobody watched it: pane id, tab id, message.
/// `(pane_id, tab_id, message, failed)`: a held exit nobody saw. `failed`
/// means a non-zero code (or a signal), which also earns a desktop notice.
type PaneTerminalExitedCallback = dyn Fn(u32, &str, &str, bool);
type PaneOpenBrowserHereCallback = dyn Fn(&gtk::Widget);
type PaneOpenUrlInBrowserCallback = dyn Fn(&gtk::Widget, &str);
type PaneOpenTerminalCommandCallback = dyn Fn(&gtk::Widget, Option<&str>, &str);
type PaneVisibilityCallback = dyn Fn(&gtk::Widget) -> bool;
type PaneShortcutStateCallback = dyn Fn() -> Rc<ResolvedShortcutConfig>;
type PaneShortcutCaptureCallback =
    dyn Fn(ShortcutId, Option<NormalizedShortcut>) -> Result<ResolvedShortcutConfig, String>;
type PaneSplitWithTabCallback = dyn Fn(&gtk::Widget, &gtk::Widget, gtk::Orientation, String, bool);
type PaneCanPromoteTabCallback = dyn Fn(&gtk::Widget, &str) -> bool;
type PanePromoteTabCallback = dyn Fn(&gtk::Widget, &str);
type PaneConfigCallback = dyn Fn() -> Rc<RefCell<AppConfig>>;
/// Returns the workspace id that owns a given pane widget, or `None` if the
/// pane is not yet attached to a workspace. Used to stamp `LIMUX_WORKSPACE_ID`
/// onto every terminal spawned inside the pane.
type PaneWorkspaceLookupCallback = dyn Fn(&gtk::Widget) -> Option<String>;

pub struct PaneCallbacks {
    pub workspace_id: String,
    pub autostart_command: Rc<RefCell<Option<String>>>,
    pub suppress_next_autostart: Cell<bool>,
    /// Consumed by the first terminal; never serialized or inherited.
    pub initial_command: RefCell<Option<String>>,
    pub on_split: Box<PaneSplitCallback>,
    pub on_close_pane: Box<PaneWidgetCallback>,
    pub on_bell: Box<PaneBellCallback>,
    pub on_desktop_notification: Box<PaneDesktopNotificationCallback>,
    pub on_open_browser_here: Box<PaneOpenBrowserHereCallback>,
    pub on_open_url_in_browser: Box<PaneOpenUrlInBrowserCallback>,
    pub on_open_terminal_command: Box<PaneOpenTerminalCommandCallback>,
    pub on_open_keybinds: Box<PaneWidgetCallback>,
    pub current_shortcuts: Box<PaneShortcutStateCallback>,
    pub on_capture_shortcut: Rc<PaneShortcutCaptureCallback>,
    pub on_pwd_changed: Box<PanePathCallback>,
    pub on_empty: Box<PaneEmptyCallback>,
    pub on_state_changed: Box<PaneSignalCallback>,
    pub on_unread_changed: Box<PaneSignalCallback>,
    pub on_terminal_exited: Box<PaneTerminalExitedCallback>,
    pub is_pane_visible: Box<PaneVisibilityCallback>,
    pub on_split_with_tab: Box<PaneSplitWithTabCallback>,
    pub can_promote_tab_to_workspace: Box<PaneCanPromoteTabCallback>,
    pub on_promote_tab_to_workspace: Box<PanePromoteTabCallback>,
    pub current_config: Box<PaneConfigCallback>,
    /// Resolve the workspace id for a given pane widget. May be `None` while
    /// the pane is still being constructed; callers treat that as "unknown".
    pub workspace_for_pane: Box<PaneWorkspaceLookupCallback>,
    /// Actual control socket path bound by the host window, when available.
    pub control_socket_path: Option<PathBuf>,
}

#[derive(Clone)]
struct TerminalTabState {
    ssh: Option<crate::ssh_session::SshConnection>,
    retry_attempt: u32,
    spawned_at: std::time::Instant,
    generation: Rc<()>,
    cwd: Rc<RefCell<Option<String>>>,
    handle: terminal::TerminalHandle,
    /// The command the tab was started with (`None` is the default shell), so
    /// an exited terminal can be restarted the same way.
    startup_command: Option<Rc<String>>,
    /// The workspace autostart command typed into this tab's shell. Its
    /// script removes itself after one run, so a restart writes a new one.
    workspace_autostart: Option<Rc<String>>,
    /// Preserve restored bindings even when no external hook record remains,
    /// until cleanup invalidates the binding.
    agent: Rc<RefCell<Option<RestorableAgentState>>>,
}

#[derive(Clone)]
pub struct TerminalShortcutTarget {
    handle: terminal::TerminalHandle,
}

impl TerminalShortcutTarget {
    pub fn perform_binding_action(&self, action: &str) -> bool {
        self.handle.perform_binding_action(action)
    }

    pub fn copy_selection_to_clipboard(&self) -> bool {
        self.handle.copy_selection_to_clipboard()
    }

    pub fn show_find(&self) -> bool {
        self.handle.show_find()
    }

    pub fn find_next(&self) -> bool {
        self.handle.find_next()
    }

    pub fn find_previous(&self) -> bool {
        self.handle.find_previous()
    }

    pub fn hide_find(&self) -> bool {
        self.handle.hide_find()
    }

    pub fn is_find_active(&self) -> bool {
        self.handle.is_find_active()
    }

    pub fn use_selection_for_find(&self) -> bool {
        self.handle.use_selection_for_find()
    }
}

#[derive(Clone)]
struct BrowserTabState {
    uri: Rc<RefCell<Option<String>>>,
    handles: BrowserHandles,
    /// The callbacks of the pane the tab is in, re-pointed when it moves.
    callbacks: Rc<RefCell<Rc<PaneCallbacks>>>,
}

#[derive(Clone)]
pub struct BrowserShortcutTarget {
    uri: Rc<RefCell<Option<String>>>,
    handles: BrowserHandles,
    callbacks: Rc<RefCell<Rc<PaneCallbacks>>>,
}

#[derive(Clone)]
pub enum FocusedShortcutTarget {
    None,
    Terminal(TerminalShortcutTarget),
    Browser(BrowserShortcutTarget),
    Keybinds,
}

#[derive(Clone)]
struct TabContextMenuContext {
    tab_strip: gtk::Box,
    content_stack: gtk::Stack,
    tab_state: Rc<RefCell<TabState>>,
    callbacks: Rc<PaneCallbacks>,
    pane_outer: gtk::Box,
    label: gtk::Label,
    pin_icon: gtk::Label,
}

// ---------------------------------------------------------------------------
// CSS
// ---------------------------------------------------------------------------

pub const PANE_CSS: &str = r#"
.limux-pane-header {
    background-color: @window_bg_color;
    color: @window_fg_color;
    border-bottom: 1px solid alpha(@window_fg_color, 0.08);
    min-height: 30px;
    padding: 0 2px;
}
.limux-tab {
    background: none;
    border: none;
    border-radius: 4px 4px 0 0;
    padding: 4px 4px 4px 10px;
    color: alpha(@window_fg_color, 0.5);
    min-height: 0;
    font-size: 12px;
}
.limux-tab:hover {
    color: alpha(@window_fg_color, 0.72);
    background: alpha(@window_fg_color, 0.04);
}
.limux-tab-active {
    color: @window_fg_color;
    background: alpha(@window_fg_color, 0.08);
}
.limux-tab-close {
    background: none;
    border: none;
    border-radius: 6px;
    padding: 2px;
    min-height: 0;
    min-width: 0;
    margin: 0 0 0 4px;
    color: alpha(@window_fg_color, 0.28);
}
.limux-tab-close:hover {
    color: alpha(@window_fg_color, 0.8);
    background: alpha(@window_fg_color, 0.08);
}
.limux-pane-action {
    background: none;
    border: none;
    border-radius: 6px;
    padding: 4px;
    min-height: 0;
    min-width: 0;
    margin: 0 1px;
    color: alpha(@window_fg_color, 0.4);
}
.limux-pane-action:hover {
    background: alpha(@window_fg_color, 0.08);
    color: alpha(@window_fg_color, 0.8);
}
.limux-split-icon {
    border: 1px solid alpha(@window_fg_color, 0.4);
    border-radius: 2px;
    min-width: 16px;
    min-height: 12px;
    padding: 0;
}
.limux-split-icon:hover {
    border-color: alpha(@window_fg_color, 0.8);
}
.limux-split-half-v {
    min-width: 6px;
    min-height: 10px;
}
.limux-split-half-h {
    min-width: 14px;
    min-height: 4px;
}
.limux-split-btn {
    background: none;
    border: none;
    border-radius: 4px;
    padding: 4px 5px;
    min-height: 0;
    min-width: 0;
}
.limux-split-btn:hover {
    background: alpha(@window_fg_color, 0.08);
}
.limux-pin-icon {
    font-size: 9px;
    margin-right: 2px;
}
.limux-tab-exited {
    opacity: 0.55;
    font-style: italic;
}
.limux-exit-banner {
    padding: 4px 6px;
    border-radius: 8px;
}
.limux-tab-unread-dot {
    color: #f59e0b;
    font-size: 9px;
    margin-right: 2px;
}
.limux-tab-rename-entry {
    padding: 1px 4px;
    min-height: 0;
    font-size: 12px;
}
.limux-browser-url-entry {
    min-height: 0;
    font-size: 12px;
}
.limux-browser-search-entry {
    min-height: 0;
    font-size: 12px;
}
.limux-browser,
.limux-browser-web-view {
    min-width: 0;
    min-height: 0;
}
.limux-tab-drop-indicator {
    background-color: @accent_bg_color;
    min-width: 2px;
    margin: 2px 0;
}
.limux-tab-overlay:drop(active) {
    box-shadow: none;
}
.limux-drop-preview {
    background: alpha(@accent_bg_color, 0.24);
    border: 1px solid alpha(@accent_bg_color, 0.65);
    border-radius: 10px;
}
.limux-drop-preview-center {
    background: alpha(@accent_bg_color, 0.14);
}
"#;

// ---------------------------------------------------------------------------
// PaneWidget builder
// ---------------------------------------------------------------------------

pub fn create_pane(
    callbacks: Rc<PaneCallbacks>,
    shortcuts: Rc<ResolvedShortcutConfig>,
    working_directory: Option<&str>,
    initial_state: Option<&PaneState>,
    skip_default_tab: bool,
) -> gtk::Box {
    let outer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(true)
        .vexpand(true)
        .build();
    outer.set_size_request(MIN_PANE_WIDTH, MIN_PANE_HEIGHT);

    // The single header line: [leading slot] tabs (left) + action icons (right)
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .build();
    header.add_css_class("limux-pane-header");

    // Empty leading slot at the very start of the header — window.rs can
    // stash the dock toggle here when the top bar is hidden and the sidebar
    // is collapsed. Hidden by default (no children = no width).
    let leading_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .build();
    leading_box.add_css_class("limux-pane-leading");
    header.append(&leading_box);

    let tab_overlay = gtk::Overlay::new();
    tab_overlay.add_css_class("limux-tab-overlay");
    tab_overlay.set_hexpand(true);

    // tab_strip holds the actual tab buttons (natural width). A WindowHandle
    // sibling to its right soaks up the remaining space so single-click drag
    // still moves the window while double-clicking the empty area opens a new
    // terminal tab in this pane.
    let tab_strip = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .build();
    let tab_drag_filler = gtk::WindowHandle::new();
    tab_drag_filler.set_hexpand(true);
    let tab_strip_wrapper = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .hexpand(true)
        .build();
    tab_strip_wrapper.append(&tab_strip);
    tab_strip_wrapper.append(&tab_drag_filler);
    // Scrolling keeps the tab buttons from increasing the pane's minimum width.
    let tab_viewport = gtk::Viewport::builder()
        .hscroll_policy(gtk::ScrollablePolicy::Natural)
        .child(&tab_strip_wrapper)
        .build();
    let tab_scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .child(&tab_viewport)
        .build();
    tab_overlay.set_child(Some(&tab_scroller));

    let drop_indicator = gtk::Box::new(gtk::Orientation::Vertical, 0);
    drop_indicator.add_css_class("limux-tab-drop-indicator");
    drop_indicator.set_halign(gtk::Align::Start);
    drop_indicator.set_valign(gtk::Align::Fill);
    drop_indicator.set_visible(false);
    tab_overlay.add_overlay(&drop_indicator);
    tab_overlay.set_clip_overlay(&drop_indicator, false);

    let content_stack = gtk::Stack::new();
    content_stack.set_transition_type(gtk::StackTransitionType::None);
    content_stack.set_hhomogeneous(false);
    content_stack.set_vhomogeneous(false);
    content_stack.set_hexpand(true);
    content_stack.set_vexpand(true);

    let content_overlay = gtk::Overlay::new();
    content_overlay.set_hexpand(true);
    content_overlay.set_vexpand(true);
    content_overlay.set_child(Some(&content_stack));

    let content_drop_overlay = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    content_drop_overlay.set_halign(gtk::Align::Start);
    content_drop_overlay.set_valign(gtk::Align::Start);
    content_drop_overlay.set_visible(false);
    content_drop_overlay.set_can_target(false);
    content_overlay.add_overlay(&content_drop_overlay);

    // Action icons (right side)
    let actions = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(1)
        .build();

    let new_term_btn = icon_button(
        "utilities-terminal-symbolic",
        &pane_action_tooltip(
            &shortcuts,
            "New terminal tab",
            Some(ShortcutId::NewTerminal),
        ),
    );
    let new_browser_btn = icon_button(
        "limux-globe-symbolic",
        &pane_action_tooltip(&shortcuts, "New browser tab", None),
    );
    let split_h_btn = icon_button(
        "limux-split-horizontal-symbolic",
        &pane_action_tooltip(&shortcuts, "Split right", Some(ShortcutId::SplitRight)),
    );
    let split_v_btn = icon_button(
        "limux-split-vertical-symbolic",
        &pane_action_tooltip(&shortcuts, "Split down", Some(ShortcutId::SplitDown)),
    );
    let close_btn = icon_button(
        "window-close-symbolic",
        &pane_action_tooltip(&shortcuts, "Close pane", Some(ShortcutId::CloseFocusedPane)),
    );

    actions.append(&new_term_btn);
    actions.append(&new_browser_btn);
    actions.append(&split_h_btn);
    actions.append(&split_v_btn);
    actions.append(&close_btn);

    header.append(&tab_overlay);
    header.append(&actions);

    outer.append(&header);
    outer.append(&content_overlay);

    let ws_wd = Rc::new(RefCell::new(
        working_directory.map(|value| value.to_string()),
    ));
    let tab_state = Rc::new(RefCell::new(TabState {
        tabs: Vec::new(),
        active_tab: None,
        active_rename_tab: None,
        reveal_queued: false,
    }));
    {
        let tab_strip = tab_strip.downgrade();
        let tab_state = Rc::downgrade(&tab_state);
        tab_scroller.hadjustment().connect_changed(move |_| {
            if let (Some(tab_strip), Some(tab_state)) = (tab_strip.upgrade(), tab_state.upgrade()) {
                queue_active_tab_reveal(&tab_strip, &tab_state);
            }
        });
    }
    let workspace_dragging = Rc::new(Cell::new(false));
    let pane_id = pane_id_for_initial_state(initial_state);
    let internals = Rc::new(PaneInternals {
        pane_id,
        empty_tab_id: OnceCell::new(),
        tab_state: tab_state.clone(),
        tab_strip: tab_strip.clone(),
        content_stack: content_stack.clone(),
        drop_indicator: drop_indicator.clone(),
        content_drop_overlay: content_drop_overlay.clone(),
        pane_outer: outer.clone(),
        leading_box: leading_box.clone(),
        callbacks: callbacks.clone(),
        working_directory: ws_wd.clone(),
        workspace_dragging: workspace_dragging.clone(),
        new_terminal_button: new_term_btn.clone(),
        split_right_button: split_h_btn.clone(),
        split_down_button: split_v_btn.clone(),
        close_pane_button: close_btn.clone(),
    });

    if let Some(saved_state) = initial_state {
        restore_tabs_from_state(&internals, working_directory, saved_state);
    } else if !skip_default_tab {
        add_terminal_tab_inner(&internals, working_directory, None, true);
    }

    {
        let pane_widget = outer.downgrade();
        new_term_btn.connect_clicked(move |_| {
            if let Some(pane_widget) = pane_widget.upgrade() {
                add_terminal_tab_to_pane(&pane_widget.upcast());
            }
        });
    }
    install_tab_strip_empty_double_click(&tab_drag_filler, &outer);
    // Handlers owned by the pane's own widgets hold it weakly: a strong ref
    // would keep a closed pane alive forever.
    {
        let pane_widget = outer.downgrade();
        new_browser_btn.connect_clicked(move |_| {
            if let Some(pane_widget) = pane_widget.upgrade() {
                add_browser_tab_to_pane(&pane_widget.upcast());
            }
        });
    }
    {
        let pw = outer.downgrade();
        let cb = callbacks.clone();
        split_h_btn.connect_clicked(move |_| {
            if let Some(pw) = pw.upgrade() {
                (cb.on_split)(&pw.upcast(), gtk::Orientation::Horizontal);
            }
        });
    }
    {
        let pw = outer.downgrade();
        let cb = callbacks.clone();
        split_v_btn.connect_clicked(move |_| {
            if let Some(pw) = pw.upgrade() {
                (cb.on_split)(&pw.upcast(), gtk::Orientation::Vertical);
            }
        });
    }
    {
        let pw = outer.downgrade();
        let cb = callbacks.clone();
        close_btn.connect_clicked(move |_| {
            if let Some(pw) = pw.upgrade() {
                (cb.on_close_pane)(&pw.upcast());
            }
        });
    }
    install_tab_strip_drop_target(&tab_overlay, &internals);
    install_content_drop_target(&internals);

    register_pane(pane_id, &internals);
    unsafe {
        outer.set_data("limux-pane-internals", internals);
    }
    outer.connect_destroy(move |_| {
        unregister_pane(pane_id);
    });

    outer
}

fn should_claim_empty_strip_press(n_press: i32) -> bool {
    n_press >= 2
}

fn should_open_tab_on_empty_strip_press(n_press: i32) -> bool {
    n_press == 2
}

fn install_tab_strip_empty_double_click(
    tab_drag_filler: &gtk::WindowHandle,
    pane_widget: &gtk::Box,
) {
    let double_click = gtk::GestureClick::new();
    double_click.set_button(gtk::gdk::BUTTON_PRIMARY);
    // Capture phase runs before GtkWindowHandle's own bubble-phase click
    // controller. Claiming all multi-presses (n_press >= 2) keeps
    // GtkWindowHandle from seeing a desynced n_press == 2 on a fast
    // triple-click and toggling window maximize, while single-click drag
    // remains unclaimed so dragging still moves the window.
    double_click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let pane_widget = pane_widget.downgrade();
    double_click.connect_pressed(move |gesture, n_press, _, _| {
        if !should_claim_empty_strip_press(n_press) {
            return;
        }
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if !should_open_tab_on_empty_strip_press(n_press) {
            return;
        }
        let pane_widget = pane_widget.clone();
        glib::idle_add_local_once(move || {
            if let Some(pane_widget) = pane_widget.upgrade() {
                add_terminal_tab_to_pane(&pane_widget.upcast());
            }
        });
    });
    tab_drag_filler.add_controller(double_click);
}

/// Cycle tabs in the focused pane. `delta`: 1 = next, -1 = prev.
pub fn cycle_tab_in_pane(pane_widget: &gtk::Widget, delta: i32) {
    let outer = pane_widget.downcast_ref::<gtk::Box>();
    let outer = match outer {
        Some(o) => o,
        None => return,
    };
    let internals: Rc<PaneInternals> = unsafe {
        match outer.data::<Rc<PaneInternals>>("limux-pane-internals") {
            Some(ptr) => ptr.as_ref().clone(),
            None => return,
        }
    };

    let ts = internals.tab_state.borrow();
    let len = ts.tabs.len();
    if len <= 1 {
        return;
    }

    let active_idx = ts
        .active_tab
        .as_ref()
        .and_then(|id| ts.tabs.iter().position(|e| e.id == *id))
        .unwrap_or(0);

    let new_idx = (active_idx as i32 + delta).rem_euclid(len as i32) as usize;
    let new_id = ts.tabs[new_idx].id.clone();
    drop(ts);

    activate_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        &new_id,
    );
    clear_tab_unread_if_visible(
        &internals.tab_state,
        &new_id,
        &internals.pane_outer.clone().upcast(),
        &internals.callbacks,
    );
    (internals.callbacks.on_state_changed)();
}

pub fn focus_active_tab_in_pane(pane_widget: &gtk::Widget) -> bool {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return false;
    };

    let target_tab_id = {
        let tab_state = internals.tab_state.borrow();
        tab_state
            .active_tab
            .clone()
            .or_else(|| tab_state.tabs.first().map(|entry| entry.id.clone()))
    };

    let Some(tab_id) = target_tab_id else {
        return false;
    };

    activate_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        &tab_id,
    );
    clear_tab_unread_if_visible_and_not_manual(
        &internals.tab_state,
        &tab_id,
        &internals.pane_outer.clone().upcast(),
        &internals.callbacks,
    );
    true
}

/// Focus the pane's active tab at once: a key typed right after a move between
/// panes must not reach the pane left behind.
pub fn grab_active_tab_focus(pane_widget: &gtk::Widget) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        focus_active_tab_content(&internals.tab_state);
    }
}

fn focus_active_tab_content(tab_state: &Rc<RefCell<TabState>>) {
    let target = {
        let state = tab_state.borrow();
        state
            .tabs
            .iter()
            .find(|entry| Some(entry.id.as_str()) == state.active_tab.as_deref())
            // Content on its way from another pane gets focus when it arrives.
            .filter(|entry| entry.content.is_mapped())
            .map(TabFocusTarget::from_entry)
    };
    if let Some(target) = target {
        target.focus();
    }
}

/// A pane's unread tabs, for jumping between unread terminals.
pub struct PaneUnreadTabs {
    pub pane_id: u32,
    /// (index in tab order, tab id) of each unread tab.
    pub unread: Vec<(usize, String)>,
    /// Index of the active tab in tab order.
    pub active_tab: usize,
}

pub fn unread_tabs_in_pane(pane_widget: &gtk::Widget) -> Option<PaneUnreadTabs> {
    let internals = find_pane_internals(pane_widget)?;
    let tabs = internals.tab_state.borrow();
    let unread = tabs
        .tabs
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.unread && matches!(entry.kind, TabKind::Terminal { .. }))
        .map(|(index, entry)| (index, entry.id.clone()))
        .collect();
    let active_tab = tabs
        .active_tab
        .as_deref()
        .and_then(|active| tabs.tabs.iter().position(|entry| entry.id == active))
        .unwrap_or(0);
    Some(PaneUnreadTabs {
        pane_id: internals.pane_id,
        unread,
        active_tab,
    })
}

pub fn active_tab_in_pane(pane_widget: &gtk::Widget) -> Option<String> {
    let internals = find_pane_internals(pane_widget)?;
    let active_tab = internals.tab_state.borrow().active_tab.clone();
    active_tab
}

pub fn tab_count_in_pane(pane_widget: &gtk::Widget) -> usize {
    find_pane_internals(pane_widget)
        .map(|internals| internals.tab_state.borrow().tabs.len())
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) fn tab_content_attached(pane_widget: &gtk::Widget, tab_id: &str) -> bool {
    find_pane_internals(pane_widget)
        .is_some_and(|internals| internals.content_stack.child_by_name(tab_id).is_some())
}

pub fn close_tab_in_pane(pane_widget: &gtk::Widget, tab_id: &str) -> bool {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return false;
    };

    let is_pinned = internals
        .tab_state
        .borrow()
        .tabs
        .iter()
        .any(|entry| entry.id == tab_id && entry.pinned);
    if is_pinned {
        return false;
    }

    remove_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        tab_id,
        &internals.callbacks,
        &internals.pane_outer,
        PaneEmptyReason::ClosedLastTab,
    );
    true
}

pub fn refresh_terminal_displays_in_root(root: &gtk::Widget) {
    for internals in pane_internals_for_root(root) {
        let tab_state = internals.tab_state.borrow();
        let active_id = tab_state.active_tab.as_deref();
        for entry in &tab_state.tabs {
            if active_id.is_some_and(|id| id != entry.id) {
                continue;
            }
            if let TabKind::Terminal { state } = &entry.kind {
                if state.handle.is_mapped() {
                    state.handle.refresh_display();
                }
            }
        }
    }
}

pub fn apply_tab_activity_config(config: &Rc<RefCell<AppConfig>>) {
    let interface = config.borrow().interface.clone();
    let panes = PANE_REGISTRY.with(|registry| {
        registry
            .borrow()
            .values()
            .filter_map(|weak| weak.upgrade())
            .collect::<Vec<_>>()
    });
    for pane in panes {
        if !Rc::ptr_eq(&(pane.callbacks.current_config)(), config) {
            continue;
        }
        let tabs = pane
            .tab_state
            .borrow()
            .tabs
            .iter()
            .map(|entry| {
                let terminal = match &entry.kind {
                    TabKind::Terminal { state } => Some(state.handle.clone()),
                    _ => None,
                };
                (entry.activity.clone(), terminal)
            })
            .collect::<Vec<_>>();
        for (activity, terminal) in tabs {
            if let Some(terminal) = terminal {
                terminal.set_output_activity_enabled(interface.show_tab_activity);
            }
            activity.configure(&interface);
        }
    }
}

pub fn activate_tab_in_pane(pane_widget: &gtk::Widget, tab_id: &str) -> bool {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return false;
    };

    let has_tab = internals
        .tab_state
        .borrow()
        .tabs
        .iter()
        .any(|entry| entry.id == tab_id);
    if !has_tab {
        return false;
    }

    activate_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        tab_id,
    );
    clear_tab_unread_if_visible(
        &internals.tab_state,
        tab_id,
        &internals.pane_outer.clone().upcast(),
        &internals.callbacks,
    );
    true
}

/// Mark `tab_id` read for a user who was just taken to it, whether or not its
/// pane is on screen yet.
pub fn mark_tab_read_in_pane(pane_widget: &gtk::Widget, tab_id: &str) {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return;
    };
    if clear_tab_unread(&internals.tab_state, tab_id) {
        (internals.callbacks.on_unread_changed)();
    }
}

/// Mark the active tab read for a user whose focus entered its pane. A tab
/// marked unread by hand stays unread.
pub fn read_active_tab_in_pane(pane_widget: &gtk::Widget) {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return;
    };
    let active_tab = internals.tab_state.borrow().active_tab.clone();
    if let Some(tab_id) = active_tab {
        clear_tab_unread_if_visible_and_not_manual(
            &internals.tab_state,
            &tab_id,
            pane_widget,
            &internals.callbacks,
        );
    }
}

/// Terminal identities and handles, including tabs that have no surface yet.
pub(crate) fn terminal_tabs_in_pane(
    pane_widget: &gtk::Widget,
) -> Vec<(String, terminal::TerminalHandle)> {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return Vec::new();
    };
    let tabs = internals
        .tab_state
        .borrow()
        .tabs
        .iter()
        .filter_map(|entry| match &entry.kind {
            TabKind::Terminal { state } => Some((entry.id.clone(), state.handle.clone())),
            _ => None,
        })
        .collect();
    tabs
}

/// Set a custom title, or clear it when the title is empty.
pub fn rename_tab_in_pane(pane_widget: &gtk::Widget, tab_id: &str, title: &str) -> bool {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return false;
    };

    let mut tab_state = internals.tab_state.borrow_mut();
    let Some(entry) = tab_state.tabs.iter_mut().find(|entry| entry.id == tab_id) else {
        return false;
    };

    entry.rename(title);
    true
}

/// Pin or unpin a tab. Pinned tabs refuse to close (see `close_tab_in_pane`).
pub fn set_tab_pinned_in_pane(pane_widget: &gtk::Widget, tab_id: &str, pinned: bool) -> bool {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return false;
    };

    let mut tab_state = internals.tab_state.borrow_mut();
    let Some(entry) = tab_state.tabs.iter_mut().find(|entry| entry.id == tab_id) else {
        return false;
    };

    entry.pinned = pinned;
    apply_pin_visuals(&entry.tab_button, pinned);
    true
}

fn set_tab_unread(entry: &mut TabEntry, unread: bool) -> bool {
    if !unread {
        entry.manual_unread = false;
    }
    if entry.unread == unread {
        return false;
    }
    entry.unread = unread;
    entry.unread_dot.set_visible(unread);
    entry.activity.set_unread(unread);
    true
}

fn set_tab_manual_unread(entry: &mut TabEntry, unread: bool) -> bool {
    entry.manual_unread = unread;
    set_tab_unread(entry, unread)
}

fn clear_tab_unread(tab_state: &Rc<RefCell<TabState>>, tab_id: &str) -> bool {
    tab_state
        .borrow_mut()
        .find_tab_mut(tab_id)
        .is_some_and(|entry| set_tab_unread(entry, false))
}

fn clear_tab_unread_if_not_manual(tab_state: &Rc<RefCell<TabState>>, tab_id: &str) -> bool {
    let mut ts = tab_state.borrow_mut();
    let Some(entry) = ts.find_tab_mut(tab_id) else {
        return false;
    };
    if entry.manual_unread {
        return false;
    }
    set_tab_unread(entry, false)
}

fn clear_tab_unread_if_visible(
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    pane_widget: &gtk::Widget,
    callbacks: &Rc<PaneCallbacks>,
) {
    if (callbacks.is_pane_visible)(pane_widget) && clear_tab_unread(tab_state, tab_id) {
        (callbacks.on_unread_changed)();
    }
}

fn clear_tab_unread_if_visible_and_not_manual(
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    pane_widget: &gtk::Widget,
    callbacks: &Rc<PaneCallbacks>,
) {
    if (callbacks.is_pane_visible)(pane_widget) && clear_tab_unread_if_not_manual(tab_state, tab_id)
    {
        (callbacks.on_unread_changed)();
    }
}

fn normalize_surface_hint(raw: &str) -> &str {
    raw.trim()
        .strip_prefix("surface:")
        .unwrap_or_else(|| raw.trim())
}

fn composite_surface_id(pane_id: u32, tab_id: &str) -> String {
    format!("{pane_id}:{tab_id}")
}

/// How a surface hint names a tab, weakest first.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum SurfaceHintMatch {
    /// `<other pane>:<tab id>`: a shell keeps the surface id it started with
    /// after its tab moves to another pane.
    StalePane,
    /// The tab's current surface id `<pane>:<tab id>`.
    SurfaceId,
    /// The tab id itself, unique in the session.
    TabId,
}

/// How `surface_hint`, with or without a `surface:` prefix, names the tab
/// `tab_id` in pane `pane_id`. The tab id is never parsed, since a restored one
/// is kept as saved, so a hint can name one tab exactly and another through a
/// stale pane: resolve with [`resolve_surface_hint`], never on the first match.
pub(crate) fn surface_hint_match(
    pane_id: u32,
    tab_id: &str,
    surface_hint: &str,
) -> Option<SurfaceHintMatch> {
    let hint = normalize_surface_hint(surface_hint);
    if hint.is_empty() || tab_id.is_empty() {
        return None;
    }
    if hint == tab_id {
        return Some(SurfaceHintMatch::TabId);
    }
    let pane = hint.strip_suffix(tab_id)?.strip_suffix(':')?;
    if pane.is_empty() || !pane.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(if pane == pane_id.to_string() {
        SurfaceHintMatch::SurfaceId
    } else {
        SurfaceHintMatch::StalePane
    })
}

#[derive(Debug, Eq, PartialEq)]
pub enum HintResolution<T> {
    NotFound,
    Unique(T),
    Ambiguous,
}

/// The candidate with the highest rank, unless another one shares it.
pub(crate) fn resolve_surface_hint<R: Ord, T>(
    candidates: impl IntoIterator<Item = (R, T)>,
) -> HintResolution<T> {
    let mut best: Option<(R, Option<T>)> = None;
    for (rank, candidate) in candidates {
        match &best {
            Some((best_rank, _)) if rank < *best_rank => {}
            Some((best_rank, _)) if rank == *best_rank => best = Some((rank, None)),
            _ => best = Some((rank, Some(candidate))),
        }
    }
    match best {
        None => HintResolution::NotFound,
        Some((_, Some(candidate))) => HintResolution::Unique(candidate),
        Some((_, None)) => HintResolution::Ambiguous,
    }
}

fn select_terminal_tab<'a>(
    pane_id: u32,
    terminal_tab_ids: impl IntoIterator<Item = &'a str>,
    active_tab: Option<&str>,
    surface_hint: Option<&str>,
) -> Option<&'a str> {
    if let Some(surface_hint) = surface_hint {
        // An explicit target must not fall back to the active tab.
        let candidates = terminal_tab_ids.into_iter().filter_map(|tab_id| {
            surface_hint_match(pane_id, tab_id, surface_hint).map(|rank| (rank, tab_id))
        });
        return match resolve_surface_hint(candidates) {
            HintResolution::Unique(tab_id) => Some(tab_id),
            HintResolution::NotFound | HintResolution::Ambiguous => None,
        };
    }
    let mut fallback = None;
    for tab_id in terminal_tab_ids {
        if active_tab == Some(tab_id) {
            return Some(tab_id);
        }
        fallback.get_or_insert(tab_id);
    }
    fallback
}

pub fn terminal_handle_for_surface(
    pane_widget: &gtk::Widget,
    surface_hint: Option<&str>,
) -> Option<(String, terminal::TerminalHandle)> {
    let internals = find_pane_internals(pane_widget)?;
    let tab_state = internals.tab_state.borrow();
    let terminal_tab_ids = tab_state.tabs.iter().filter_map(|entry| {
        matches!(entry.kind, TabKind::Terminal { .. }).then_some(entry.id.as_str())
    });
    let tab_id = select_terminal_tab(
        internals.pane_id,
        terminal_tab_ids,
        tab_state.active_tab.as_deref(),
        surface_hint,
    )?;
    let entry = tab_state.tabs.iter().find(|entry| entry.id == tab_id)?;
    let TabKind::Terminal { state } = &entry.kind else {
        return None;
    };
    Some((
        composite_surface_id(internals.pane_id, tab_id),
        state.handle.clone(),
    ))
}

pub fn browser_target_for_surface(
    pane_widget: &gtk::Widget,
    surface_hint: Option<&str>,
) -> Option<(String, String, BrowserShortcutTarget)> {
    let internals = find_pane_internals(pane_widget)?;
    let tab_state = internals.tab_state.borrow();
    let browser_tab_ids = tab_state.tabs.iter().filter_map(|entry| {
        matches!(entry.kind, TabKind::Browser { .. }).then_some(entry.id.as_str())
    });
    let tab_id = select_terminal_tab(
        internals.pane_id,
        browser_tab_ids,
        tab_state.active_tab.as_deref(),
        surface_hint,
    )?;
    let entry = tab_state.tabs.iter().find(|entry| entry.id == tab_id)?;
    let TabKind::Browser { state } = &entry.kind else {
        return None;
    };
    Some((
        composite_surface_id(internals.pane_id, tab_id),
        entry.title_label.label().to_string(),
        BrowserShortcutTarget {
            uri: state.uri.clone(),
            handles: state.handles.clone(),
            callbacks: state.callbacks.clone(),
        },
    ))
}

pub fn browser_target_for_root(
    root: &gtk::Widget,
) -> Option<(String, String, BrowserShortcutTarget)> {
    pane_internals_for_root(root)
        .into_iter()
        .find_map(|internals| {
            let pane_widget: gtk::Widget = internals.pane_outer.clone().upcast();
            browser_target_for_surface(&pane_widget, None)
        })
}

pub fn navigate_browser_surface(
    pane_widget: &gtk::Widget,
    surface_hint: Option<&str>,
    url: &str,
) -> Option<(String, String)> {
    let internals = find_pane_internals(pane_widget)?;
    let (surface_id, title, handles, uri_cell, callbacks) = {
        let tab_state = internals.tab_state.borrow();
        let browser_tab_ids = tab_state.tabs.iter().filter_map(|entry| {
            matches!(entry.kind, TabKind::Browser { .. }).then_some(entry.id.as_str())
        });
        let tab_id = select_terminal_tab(
            internals.pane_id,
            browser_tab_ids,
            tab_state.active_tab.as_deref(),
            surface_hint,
        )?;
        let entry = tab_state.tabs.iter().find(|entry| entry.id == tab_id)?;
        let TabKind::Browser { state } = &entry.kind else {
            return None;
        };
        let callbacks = state.callbacks.borrow().clone();
        (
            composite_surface_id(internals.pane_id, tab_id),
            entry.title_label.label().to_string(),
            state.handles.clone(),
            state.uri.clone(),
            callbacks,
        )
    };

    *uri_cell.borrow_mut() = Some(url.to_string());
    handles.navigate(url);

    (callbacks.on_state_changed)();
    Some((surface_id, title))
}

pub fn tab_ids_in_pane(pane_widget: &gtk::Widget) -> Vec<String> {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return Vec::new();
    };
    let tab_state = internals.tab_state.borrow();
    tab_state
        .tabs
        .iter()
        .map(|entry| entry.id.clone())
        .collect()
}

pub(crate) fn preserved_active_tab_for_batch_move<'a>(
    source_active_tab: Option<&'a str>,
    tabs_to_move: &[String],
) -> Option<&'a str> {
    source_active_tab.filter(|active| tabs_to_move.iter().any(|tab_id| tab_id == active))
}

pub fn move_tabs_preserving_active(
    source_pane: &gtk::Widget,
    tabs_to_move: &[String],
    dest_pane: &gtk::Widget,
) -> bool {
    let source_active = active_tab_in_pane(source_pane);
    let preserved_active =
        preserved_active_tab_for_batch_move(source_active.as_deref(), tabs_to_move)
            .map(str::to_owned);
    let mut moved_any = false;
    for tab_id in tabs_to_move {
        if move_tab_to_pane(source_pane, tab_id, dest_pane) {
            moved_any = true;
        }
    }
    if moved_any {
        if let Some(active_tab_id) = preserved_active.as_deref() {
            let _ = activate_tab_in_pane(dest_pane, active_tab_id);
        }
    }
    moved_any
}

#[cfg(test)]
mod batch_move_tests {
    use super::preserved_active_tab_for_batch_move;

    #[test]
    fn batch_move_preserves_source_active_tab_when_included_in_moved_set() {
        let tabs = vec![
            "tab-a".to_string(),
            "tab-b".to_string(),
            "tab-c".to_string(),
        ];
        assert_eq!(
            preserved_active_tab_for_batch_move(Some("tab-a"), &tabs),
            Some("tab-a")
        );
        assert_eq!(
            preserved_active_tab_for_batch_move(Some("tab-b"), &tabs),
            Some("tab-b")
        );
        assert_eq!(
            preserved_active_tab_for_batch_move(Some("tab-other"), &tabs),
            None
        );
        assert_eq!(preserved_active_tab_for_batch_move(None, &tabs), None);
    }
}

// ---------------------------------------------------------------------------
// Internal tab state
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum TabKind {
    // Boxed: the terminal's state is far larger than the other kinds'.
    Terminal { state: Box<TerminalTabState> },
    Browser { state: BrowserTabState },
    Keybinds,
}

impl TabKind {
    /// The label a tab of this kind carries before anything overrides it.
    fn default_title(&self) -> &'static str {
        match self {
            Self::Terminal { .. } => "Terminal",
            Self::Browser { .. } => "Browser",
            Self::Keybinds => "Keybinds",
        }
    }
}

enum TabFocusTarget {
    Terminal(terminal::TerminalHandle),
    Browser(BrowserHandles),
    Widget(gtk::Widget),
}

impl TabFocusTarget {
    fn from_entry(entry: &TabEntry) -> Self {
        match &entry.kind {
            TabKind::Terminal { .. }
                if entry
                    .title_label
                    .has_css_class(exit_hold::EXITED_TAB_CSS_CLASS) =>
            {
                exit_hold::restart_button_in(&entry.content)
                    .map(|button| Self::Widget(button.upcast()))
                    .unwrap_or_else(|| Self::Widget(entry.content.clone()))
            }
            TabKind::Terminal { state } => Self::Terminal(state.handle.clone()),
            TabKind::Browser { state } => Self::Browser(state.handles.clone()),
            TabKind::Keybinds => Self::Widget(entry.content.clone()),
        }
    }

    fn focus(self) {
        match self {
            Self::Terminal(handle) => {
                handle.focus_surface();
            }
            Self::Browser(handles) => {
                handles.focus_content();
            }
            Self::Widget(widget) => {
                if widget.is_focus() || widget.can_focus() {
                    widget.grab_focus();
                } else {
                    widget.child_focus(gtk::DirectionType::TabForward);
                }
            }
        }
    }
}

struct TabEntry {
    id: String,
    tab_button: gtk::Box,
    title_label: gtk::Label,
    unread_dot: gtk::Label,
    activity: TabActivity,
    content: gtk::Widget,
    custom_name: Option<String>,
    automatic_title: Option<String>,
    pinned: bool,
    unread: bool,
    manual_unread: bool,
    kind: TabKind,
}

impl TabEntry {
    fn rename(&mut self, title: &str) {
        let title = title.trim();
        self.custom_name = (!title.is_empty()).then(|| title.to_string());
        self.title_label.set_text(
            self.custom_name
                .as_deref()
                .or(self.automatic_title.as_deref())
                .unwrap_or_else(|| self.kind.default_title()),
        );
    }

    fn prepare_for_removal(&self) {
        match &self.kind {
            TabKind::Terminal { state } => state.handle.shutdown(),
            TabKind::Browser { state } => state.handles.prepare_for_removal(),
            TabKind::Keybinds => {}
        }
    }
}

struct TabState {
    tabs: Vec<TabEntry>,
    active_tab: Option<String>,
    active_rename_tab: Option<String>,
    reveal_queued: bool,
}

/// Shared internals stored on the pane outer Box for external access.
pub struct PaneInternals {
    pane_id: u32,
    /// Id of the terminal saved for this pane while it is kept open without
    /// tabs. It never changes, so the saved session does not either.
    empty_tab_id: OnceCell<String>,
    tab_state: Rc<std::cell::RefCell<TabState>>,
    tab_strip: gtk::Box,
    content_stack: gtk::Stack,
    drop_indicator: gtk::Box,
    content_drop_overlay: gtk::Box,
    pane_outer: gtk::Box,
    leading_box: gtk::Box,
    callbacks: Rc<PaneCallbacks>,
    working_directory: Rc<std::cell::RefCell<Option<String>>>,
    workspace_dragging: Rc<Cell<bool>>,
    new_terminal_button: gtk::Button,
    split_right_button: gtk::Button,
    split_down_button: gtk::Button,
    close_pane_button: gtk::Button,
}

impl TabState {
    fn find_tab_mut(&mut self, id: &str) -> Option<&mut TabEntry> {
        self.tabs.iter_mut().find(|e| e.id == id)
    }
}

// ---------------------------------------------------------------------------
// Icon button helper
// ---------------------------------------------------------------------------

fn icon_button(icon_name: &str, tooltip: &str) -> gtk::Button {
    let btn = gtk::Button::builder()
        .icon_name(icon_name)
        .tooltip_text(tooltip)
        .has_frame(false)
        .valign(gtk::Align::Center)
        .build();
    btn.add_css_class("limux-pane-action");
    btn
}

fn pane_action_tooltip(
    shortcuts: &ResolvedShortcutConfig,
    base: &str,
    shortcut_id: Option<ShortcutId>,
) -> String {
    shortcut_id
        .map(|id| shortcuts.tooltip_text(id, base))
        .unwrap_or_else(|| base.to_string())
}

/// Create a split-pane icon button with two rectangles separated by a divider.
/// Horizontal = left|right panes, Vertical = top/bottom panes.
#[allow(dead_code)]
fn split_icon_button(orientation: gtk::Orientation, tooltip: &str) -> gtk::Button {
    let icon = gtk::Box::new(orientation, 1);
    icon.add_css_class("limux-split-icon");

    let (class_name, count) = match orientation {
        gtk::Orientation::Horizontal => ("limux-split-half-v", 2),
        _ => ("limux-split-half-h", 2),
    };

    for _ in 0..count {
        let half = gtk::Box::new(gtk::Orientation::Vertical, 0);
        half.add_css_class(class_name);
        icon.append(&half);
    }

    let btn = gtk::Button::builder()
        .child(&icon)
        .tooltip_text(tooltip)
        .has_frame(false)
        .build();
    btn.add_css_class("limux-split-btn");
    btn
}

// ---------------------------------------------------------------------------
// Tab creation
// ---------------------------------------------------------------------------

struct TerminalTabOptions<'a> {
    id: Option<&'a str>,
    custom_name: Option<&'a str>,
    pinned: bool,
    cwd: Option<&'a str>,
    agent: Option<RestorableAgentState>,
    ssh: Option<crate::ssh_session::SshConnection>,
    startup_command: Option<&'a str>,
}

struct BrowserTabOptions<'a> {
    id: Option<&'a str>,
    custom_name: Option<&'a str>,
    pinned: bool,
    uri: Option<&'a str>,
}

struct KeybindsTabOptions<'a> {
    id: Option<&'a str>,
    custom_name: Option<&'a str>,
    pinned: bool,
}

struct KeybindsTabInput<'a> {
    shortcuts: Rc<ResolvedShortcutConfig>,
    on_capture: Rc<PaneShortcutCaptureCallback>,
    options: Option<KeybindsTabOptions<'a>>,
}

fn restore_tabs_from_state(
    internals: &Rc<PaneInternals>,
    working_directory: Option<&str>,
    saved_state: &PaneState,
) {
    if saved_state.tabs.is_empty() {
        add_terminal_tab_inner(internals, working_directory, None, true);
        return;
    }

    for saved_tab in &saved_state.tabs {
        match &saved_tab.content {
            TabContentState::Terminal { cwd, agent, ssh } => add_terminal_tab_inner(
                internals,
                cwd.as_deref().or(working_directory),
                Some(TerminalTabOptions {
                    id: Some(saved_tab.id.as_str()),
                    custom_name: saved_tab.custom_name.as_deref(),
                    pinned: saved_tab.pinned,
                    cwd: cwd.as_deref().or(working_directory),
                    agent: agent.clone(),
                    ssh: ssh.as_deref().cloned(),
                    startup_command: None,
                }),
                false,
            ),
            TabContentState::Browser { uri } => add_browser_tab_inner(
                internals,
                Some(BrowserTabOptions {
                    id: Some(saved_tab.id.as_str()),
                    custom_name: saved_tab.custom_name.as_deref(),
                    pinned: saved_tab.pinned,
                    uri: uri.as_deref(),
                }),
                false,
            ),
            TabContentState::Keybinds {} => add_keybind_editor_tab_inner(
                internals,
                KeybindsTabInput {
                    shortcuts: (internals.callbacks.current_shortcuts)(),
                    on_capture: internals.callbacks.on_capture_shortcut.clone(),
                    options: Some(KeybindsTabOptions {
                        id: Some(saved_tab.id.as_str()),
                        custom_name: saved_tab.custom_name.as_deref(),
                        pinned: saved_tab.pinned,
                    }),
                },
                false,
            ),
            // Settings now open in a transient dialog rather than a persisted tab.
            TabContentState::Settings {} => {}
        }
    }

    if internals.tab_state.borrow().tabs.is_empty() {
        add_terminal_tab_inner(internals, working_directory, None, false);
    }

    let active_tab_id = saved_state
        .active_tab_id
        .as_deref()
        .filter(|candidate| {
            internals
                .tab_state
                .borrow()
                .tabs
                .iter()
                .any(|tab| tab.id == *candidate)
        })
        .map(|value| value.to_string())
        .or_else(|| {
            internals
                .tab_state
                .borrow()
                .tabs
                .first()
                .map(|tab| tab.id.clone())
        });

    if let Some(active_tab_id) = active_tab_id {
        activate_tab_with_focus(
            &internals.tab_strip,
            &internals.content_stack,
            &internals.tab_state,
            &active_tab_id,
            false,
        );
    }
}

fn make_terminal_callbacks(
    internals: &Rc<PaneInternals>,
    tab_id: &str,
    title_label: &gtk::Label,
    term_cwd: &Rc<RefCell<Option<String>>>,
    is_ssh: bool,
) -> TerminalCallbacks {
    let tid_for_title = tab_id.to_string();
    let title_label = title_label.clone();
    let state_for_title = internals.tab_state.clone();
    let callbacks_for_bell = internals.callbacks.clone();
    let callbacks_for_pwd = internals.callbacks.clone();
    let callbacks_for_browser_here = internals.callbacks.clone();
    let callbacks_for_open_url = internals.callbacks.clone();
    let callbacks_for_classify = internals.callbacks.clone();
    let callbacks_for_split_right = internals.callbacks.clone();
    let callbacks_for_split_down = internals.callbacks.clone();
    let callbacks_for_keybinds = internals.callbacks.clone();
    let callbacks_for_identity = internals.callbacks.clone();
    let term_cwd_for_pwd = term_cwd.clone();
    let term_cwd_for_open_url = term_cwd.clone();
    let term_cwd_for_classify = term_cwd.clone();
    let tid_for_close = tab_id.to_string();
    let tid_for_notification = tab_id.to_string();
    let pane_id = internals.pane_id;

    TerminalCallbacks {
        image_paste_destination: Box::new({
            let tab_id = tab_id.to_string();
            move || image_paste_destination_for_tab(&tab_id)
        }),
        on_output_activity: Rc::new({
            let tab_state = Rc::downgrade(&internals.tab_state);
            let tab_id = tab_id.to_string();
            move |at| {
                let activity = tab_state.upgrade().and_then(|tab_state| {
                    tab_state
                        .borrow()
                        .tabs
                        .iter()
                        .find(|entry| entry.id == tab_id)
                        .map(|entry| entry.activity.clone())
                });
                if let Some(activity) = activity {
                    activity.record_output(at);
                }
            }
        }),
        on_title_changed: Box::new(move |title: &str| {
            if title.is_empty() {
                return;
            }
            let display = display_terminal_title(title);
            if let Some(entry) = state_for_title.borrow_mut().find_tab_mut(&tid_for_title) {
                if entry.automatic_title.as_deref() == Some(display.as_str()) {
                    return;
                }
                entry.automatic_title = Some(display.clone());
                if entry.custom_name.is_some() {
                    return;
                }
            }
            title_label.set_label(&display);
        }),
        on_pwd_changed: Box::new(move |pwd: &str| {
            if is_ssh {
                return;
            }
            let tab_changed = {
                let mut current = term_cwd_for_pwd.borrow_mut();
                if current.as_deref() == Some(pwd) {
                    false
                } else {
                    *current = Some(pwd.to_string());
                    true
                }
            };
            // Always let the workspace check whether workspace.cwd diverged
            // (for example after another tab changed directory); it skips
            // work and saves when workspace.cwd already matches.
            (callbacks_for_pwd.on_pwd_changed)(pwd);
            if tab_changed {
                (callbacks_for_pwd.on_state_changed)();
            }
        }),
        on_desktop_notification: Box::new({
            let callbacks = internals.callbacks.clone();
            let tab_id = tid_for_notification.clone();
            move |title: &str, body: &str, source_focused: bool| {
                (callbacks.on_desktop_notification)(title, body, source_focused, pane_id, &tab_id);
            }
        }),
        on_bell: Box::new({
            let tab_id = tid_for_notification.clone();
            move |source_focused| {
                (callbacks_for_bell.on_bell)(source_focused, pane_id, &tab_id);
            }
        }),
        on_close: Box::new(move |exit| {
            let tab_id = tid_for_close.clone();
            // Whether someone watched it end is decided now: the user may open
            // the tab before the deferred handler runs.
            let seen = terminal_tab_owner(&tab_id).and_then(|pane| {
                let (generation, active, driven) = {
                    let tabs = pane.tab_state.borrow();
                    let entry = tabs.tabs.iter().find(|entry| entry.id == tab_id)?;
                    let TabKind::Terminal { state } = &entry.kind else {
                        return None;
                    };
                    let active = tabs.active_tab.as_deref() == Some(tab_id.as_str());
                    let driven = state.handle.driven_within(exit_hold::DRIVEN_EXIT_WINDOW);
                    (state.generation.clone(), active, driven)
                };
                let seen = if active && pane_is_visible(&pane) {
                    exit_hold::ExitSeen::Watched
                } else if driven {
                    exit_hold::ExitSeen::Driven
                } else {
                    exit_hold::ExitSeen::Unseen
                };
                Some((generation, seen))
            });
            if let Some((generation, seen)) = seen {
                glib::idle_add_local_once(move || {
                    handle_terminal_exit(&tab_id, exit, &generation, seen)
                });
            }
        }),
        on_open_url: Box::new({
            let pane_outer = internals.pane_outer.clone();
            move |url, request| {
                if link_uri::is_safe_external_url(url) {
                    let configured_destination = (callbacks_for_open_url.current_config)()
                        .borrow()
                        .links
                        .open_destination;
                    let Some(destination) =
                        resolved_link_destination(configured_destination, request, url)
                    else {
                        eprintln!("limux: refusing external URL request {request:?}: {url}");
                        return;
                    };
                    let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                    if destination == LinkOpenDestination::BrowserTab {
                        (callbacks_for_open_url.on_open_url_in_browser)(&pane_widget, url);
                    } else {
                        open_url_in_external_browser(url);
                    }
                    return;
                }
                let cwd = term_cwd_for_open_url.borrow().clone();
                let cwd_path = cwd.as_deref().map(Path::new);
                let Some(target) = local_file_link::classify_local_link(url, cwd_path, is_ssh)
                else {
                    eprintln!("limux: refusing to open link: {url:?}");
                    return;
                };
                let files_config = (callbacks_for_open_url.current_config)()
                    .borrow()
                    .files
                    .clone();
                let action = match request {
                    LinkOpenRequest::ShowInFolder => LocalFileAction::ShowInFolder,
                    LinkOpenRequest::DefaultApp => LocalFileAction::DefaultApp,
                    LinkOpenRequest::Configured | LinkOpenRequest::Destination(_) => {
                        LocalFileAction::Configured
                    }
                };
                let pane_widget = pane_outer.upcast_ref::<gtk::Widget>();
                local_file_link::open_local_target(
                    pane_widget,
                    &target,
                    action,
                    cwd_path,
                    &files_config,
                    |dir, command| {
                        (callbacks_for_open_url.on_open_terminal_command)(
                            pane_widget,
                            dir,
                            command,
                        );
                    },
                );
            }
        }),
        classify_local_file_link: Box::new(move |url| {
            let cwd = term_cwd_for_classify.borrow().clone();
            let files_config = (callbacks_for_classify.current_config)()
                .borrow()
                .files
                .clone();
            local_file_link::classify_local_link(url, cwd.as_deref().map(Path::new), is_ssh)
                .map(|target| local_file_link::menu_kind(&target, &files_config))
        }),
        on_open_browser_here: Box::new({
            let pane_outer = internals.pane_outer.clone();
            move || {
                let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                (callbacks_for_browser_here.on_open_browser_here)(&pane_widget);
            }
        }),
        on_split_right: Box::new({
            let pane_outer = internals.pane_outer.clone();
            move || {
                let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                (callbacks_for_split_right.on_split)(&pane_widget, gtk::Orientation::Horizontal);
            }
        }),
        on_split_down: Box::new({
            let pane_outer = internals.pane_outer.clone();
            move || {
                let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                (callbacks_for_split_down.on_split)(&pane_widget, gtk::Orientation::Vertical);
            }
        }),
        on_open_keybinds: Box::new({
            let pane_outer = internals.pane_outer.clone();
            move |_anchor| {
                let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                (callbacks_for_keybinds.on_open_keybinds)(&pane_widget);
            }
        }),
        identity: Box::new({
            let pane_outer = internals.pane_outer.clone();
            let surface_id = format!("{}:{}", internals.pane_id, tab_id);
            move || {
                let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                terminal::TerminalIdentity {
                    workspace_id: (callbacks_for_identity.workspace_for_pane)(&pane_widget),
                    surface_id: surface_id.clone(),
                }
            }
        }),
        hover_focus: Box::new({
            let callbacks = internals.callbacks.clone();
            let pane_outer = internals.pane_outer.clone();
            move || {
                let config = (callbacks.current_config)();
                let hover_focus = config.borrow().focus.hover_terminal_focus;
                // A rename in any pane of the window blocks it: losing the
                // focus commits the half-typed name.
                hover_focus
                    && !pane_outer
                        .root()
                        .and_then(|root| root.focus())
                        .filter(|focus| !focus.is::<gtk::GLArea>())
                        .and_then(|focus| focus.ancestor(gtk::Entry::static_type()))
                        .is_some_and(|entry| entry.has_css_class(TAB_RENAME_ENTRY_CSS_CLASS))
            }
        }),
        copy_selection_to_clipboard: Box::new({
            let callbacks = internals.callbacks.clone();
            move || {
                let config = (callbacks.current_config)();
                let copy_selection_to_clipboard =
                    config.borrow().clipboard.copy_selection_to_clipboard;
                copy_selection_to_clipboard
            }
        }),
    }
}

fn display_terminal_title(title: &str) -> String {
    let mut indices = title.char_indices();
    let Some((truncate_at, _)) = indices.nth(21) else {
        return title.to_string();
    };
    if indices.next().is_none() {
        return title.to_string();
    }
    format!("{}…", &title[..truncate_at])
}

fn resolved_link_destination(
    configured: LinkOpenDestination,
    request: LinkOpenRequest,
    url: &str,
) -> Option<LinkOpenDestination> {
    if !link_uri::is_safe_external_url(url) {
        return None;
    }

    let destination = match request {
        LinkOpenRequest::Configured => configured,
        LinkOpenRequest::Destination(destination) => destination,
        LinkOpenRequest::DefaultApp | LinkOpenRequest::ShowInFolder => return None,
    }
    .effective(cfg!(feature = "webkit"));
    if destination == LinkOpenDestination::BrowserTab && !link_uri::is_embedded_browser_url(url) {
        return Some(LinkOpenDestination::DefaultBrowser);
    }
    Some(destination)
}

pub(crate) fn spawn_xdg_open(url: &str) {
    // Fallback: spawn xdg-open. Loses activation but at least delivers the URL
    // in AppImage / sandboxed contexts where the bundled GIO can't dispatch.
    // Reap the child in a detached thread — xdg-open exits as soon as it
    // hands the URL off to the registered handler, and a dropped Child would
    // otherwise linger as a <defunct> entry until the host process exits.
    match std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => {
            eprintln!("limux: failed to spawn xdg-open for {url}: {err}");
        }
    }
}

fn open_url_in_external_browser(url: &str) {
    if !link_uri::is_safe_external_url(url) {
        eprintln!("limux: refusing to open URL with unrecognized scheme: {url}");
        return;
    }

    // Use the GDK display's launch context asynchronously so GIO emits an
    // xdg-activation token without stalling the GTK main thread if a portal or
    // D-Bus handler is slow.
    if let Some(display) = gtk::gdk::Display::default() {
        let context = display.app_launch_context();
        let fallback_url = url.to_string();
        gtk::gio::AppInfo::launch_default_for_uri_async(
            url,
            Some(&context),
            gtk::gio::Cancellable::NONE,
            move |result| {
                if let Err(err) = result {
                    eprintln!("limux: gio launch failed, falling back to xdg-open: {err}");
                    spawn_xdg_open(&fallback_url);
                }
            },
        );
        return;
    }

    spawn_xdg_open(url);
}

fn build_terminal_env(internals: &Rc<PaneInternals>, tab_id: &str) -> Vec<(String, String)> {
    let pane_widget: gtk::Widget = internals.pane_outer.clone().upcast();
    let workspace_id_for_env = (internals.callbacks.workspace_for_pane)(&pane_widget);
    let surface_id_for_env = format!("{}:{}", internals.pane_id, tab_id);
    let mut extra_env: Vec<(String, String)> = Vec::new();
    if let Some(ws) = workspace_id_for_env {
        extra_env.push(("LIMUX_WORKSPACE_ID".to_string(), ws));
    }
    extra_env.push(("LIMUX_SURFACE_ID".to_string(), surface_id_for_env));
    extra_env.push(("LIMUX_PANE_ID".to_string(), internals.pane_id.to_string()));
    extra_env.push(("LIMUX_TAB_ID".to_string(), tab_id.to_string()));
    extra_env.extend(crate::terminal_child_environment_overrides());
    if let Some(sock) = internals
        .callbacks
        .control_socket_path
        .as_deref()
        .and_then(|path| path.to_str())
    {
        extra_env.push(("LIMUX_SOCKET".to_string(), sock.to_string()));
    } else {
        // When this host has no bound control socket, clear any inherited
        // socket variables so terminals do not silently target another window.
        extra_env.push(("LIMUX_SOCKET".to_string(), String::new()));
        extra_env.push(("LIMUX_SOCKET_PATH".to_string(), String::new()));
    }
    extra_env
}

/// Build a fresh terminal widget (callbacks + env + surface) for `tab_id`.
///
/// This is the reusable half of tab creation: it does not touch the tab strip,
/// the content stack, or `TabState`, so it can serve both the initial spawn
/// ([`add_terminal_tab_inner`]) and an in-place auto-reconnect respawn
/// ([`respawn_terminal_tab`]). The launch options carry the command, initial
/// input, and whether first realization may acquire focus.
fn build_terminal_widget(
    internals: &Rc<PaneInternals>,
    tab_id: &str,
    title_label: &gtk::Label,
    term_cwd: &Rc<RefCell<Option<String>>>,
    is_ssh: bool,
    working_directory: Option<&str>,
    mut options: terminal::TerminalOptions,
) -> terminal::TerminalWidget {
    let term_callbacks = make_terminal_callbacks(internals, tab_id, title_label, term_cwd, is_ssh);
    let config = (internals.callbacks.current_config)();
    options.track_output_activity = config.borrow().interface.show_tab_activity;
    options.saved_font_size = config.borrow().font_size;
    options.extra_env = build_terminal_env(internals, tab_id);
    terminal::create_terminal(working_directory, options, term_callbacks)
}

/// Remove a terminal tab through the shared [`remove_tab`] path. Idempotent:
/// calling it for an already-removed tab is a no-op.
fn remove_terminal_tab(internals: &Rc<PaneInternals>, tab_id: &str) {
    remove_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        tab_id,
        &internals.callbacks,
        &internals.pane_outer,
        PaneEmptyReason::ClosedLastTab,
    );
}

fn image_paste_destination_for_tab(tab_id: &str) -> Result<terminal::ImagePasteDestination, ()> {
    let pane = terminal_tab_owner(tab_id).ok_or(())?;
    let tabs = pane.tab_state.borrow();
    let entry = tabs
        .tabs
        .iter()
        .find(|entry| entry.id == tab_id)
        .ok_or(())?;
    match &entry.kind {
        TabKind::Terminal { state } => Ok(match state.ssh.as_ref() {
            Some(ssh) => terminal::ImagePasteDestination::Ssh(ssh.target().clone()),
            None => terminal::ImagePasteDestination::Local,
        }),
        _ => Err(()),
    }
}

// Resolve by tab identity on each callback: tabs can move during backoff.
fn terminal_tab_owner(tab_id: &str) -> Option<Rc<PaneInternals>> {
    PANE_REGISTRY.with(|registry| {
        registry
            .borrow()
            .values()
            .filter_map(|pane| pane.upgrade())
            .find(|pane| {
                pane.tab_state
                    .borrow()
                    .tabs
                    .iter()
                    .any(|tab| tab.id == tab_id)
            })
    })
}

/// `exit` is `None` when the surface asked to close itself rather than its
/// child exiting. `seen`: who, if anyone, saw the process end.
fn handle_terminal_exit(
    tab_id: &str,
    exit: Option<crate::terminal::ChildExit>,
    generation: &Rc<()>,
    seen: exit_hold::ExitSeen,
) {
    let code = exit.map(|exit| exit.code);
    let Some(internals) = terminal_tab_owner(tab_id) else {
        return;
    };
    enum ExitStep {
        Reconnect(Rc<()>, std::time::Duration),
        Decide,
        Hold(String, bool),
    }
    let step = {
        let mut tabs = internals.tab_state.borrow_mut();
        let Some(entry) = tabs.find_tab_mut(tab_id) else {
            return;
        };
        let TabKind::Terminal { state } = &mut entry.kind else {
            return;
        };
        // Closing and restoring a workspace can reuse this tab ID before the
        // idle callback runs. An old surface must not act on its replacement.
        if !Rc::ptr_eq(&state.generation, generation) {
            return;
        }
        match &state.ssh {
            Some(ssh) if crate::ssh_session::should_reconnect(code, ssh.auto_reconnect) => {
                if state.spawned_at.elapsed() >= std::time::Duration::from_secs(60) {
                    state.retry_attempt = 0;
                }
                state.retry_attempt = state.retry_attempt.saturating_add(1);
                entry.title_label.set_tooltip_text(Some(
                    "SSH disconnected; reconnecting. Close the tab to stop.",
                ));
                ExitStep::Reconnect(
                    state.generation.clone(),
                    crate::ssh_session::retry_delay(state.retry_attempt),
                )
            }
            // Retain errors and the saved target (e.g. tmux is not installed).
            Some(_) if code.is_some_and(|code| code != 0) => ExitStep::Hold(
                format!("SSH exited with code {}", code.unwrap_or_default()),
                seen != exit_hold::ExitSeen::Watched,
            ),
            _ => ExitStep::Decide,
        }
    };
    match step {
        ExitStep::Reconnect(generation, delay) => {
            let tab_id = tab_id.to_string();
            glib::timeout_add_local_once(delay, move || respawn_terminal_tab(&tab_id, &generation));
        }
        ExitStep::Hold(message, background) => {
            hold_exited_terminal(&internals, tab_id, &message, background, true);
        }
        ExitStep::Decide => match exit_hold::exit_disposition(exit, seen) {
            exit_hold::ExitDisposition::Close => remove_terminal_tab(&internals, tab_id),
            exit_hold::ExitDisposition::Hold { notify } => {
                let message = exit_hold::exit_message(code.unwrap_or_default());
                let failed = exit_hold::exit_failed(code);
                hold_exited_terminal(&internals, tab_id, &message, notify, failed);
            }
        },
    }
}

fn pane_is_visible(internals: &Rc<PaneInternals>) -> bool {
    (internals.callbacks.is_pane_visible)(&internals.pane_outer.clone().upcast())
}

/// Keep an exited terminal's tab, output and project, with a banner to
/// restart or close it. `notify` marks it unread for a user who did not see
/// the exit.
fn hold_exited_terminal(
    internals: &Rc<PaneInternals>,
    tab_id: &str,
    message: &str,
    notify: bool,
    failed: bool,
) {
    let (title_label, content, handle, generation) = {
        let tabs = internals.tab_state.borrow();
        let Some(entry) = tabs.tabs.iter().find(|entry| entry.id == tab_id) else {
            return;
        };
        let TabKind::Terminal { state } = &entry.kind else {
            return;
        };
        (
            entry.title_label.clone(),
            entry.content.clone(),
            state.handle.clone(),
            state.generation.clone(),
        )
    };
    title_label.add_css_class(exit_hold::EXITED_TAB_CSS_CLASS);
    title_label.set_tooltip_text(Some(&format!("{message}. Restart or close this tab.")));

    let banner = exit_hold::build_exit_banner(
        message,
        {
            let tab_id = tab_id.to_string();
            let generation = generation.clone();
            move || respawn_terminal_tab(&tab_id, &generation)
        },
        {
            let tab_id = tab_id.to_string();
            move || close_exited_terminal_tab(&tab_id, &generation)
        },
    );
    if !handle.add_overlay(&banner.root) {
        // No terminal overlay to hold the tab in; fall back to closing it.
        remove_terminal_tab(internals, tab_id);
        return;
    }
    if terminal::focus_is_within(&content) {
        banner.restart_button.grab_focus();
    }
    if notify {
        (internals.callbacks.on_terminal_exited)(internals.pane_id, tab_id, message, failed);
    }
}

fn close_exited_terminal_tab(tab_id: &str, generation: &Rc<()>) {
    let Some(internals) = terminal_tab_owner(tab_id) else {
        return;
    };
    let current = {
        let tabs = internals.tab_state.borrow();
        tabs.tabs.iter().any(|entry| {
            entry.id == tab_id
                && matches!(&entry.kind, TabKind::Terminal { state } if Rc::ptr_eq(&state.generation, generation))
        })
    };
    if current {
        remove_terminal_tab(&internals, tab_id);
    }
}

fn respawn_terminal_tab(tab_id: &str, generation: &Rc<()>) {
    let Some(internals) = terminal_tab_owner(tab_id) else {
        return;
    };
    let (content, handle, focused) = {
        let tabs = internals.tab_state.borrow();
        let Some(entry) = tabs.tabs.iter().find(|entry| entry.id == tab_id) else {
            return;
        };
        let TabKind::Terminal { state } = &entry.kind else {
            return;
        };
        if !Rc::ptr_eq(&state.generation, generation) {
            return;
        }
        (
            entry.content.clone(),
            state.handle.clone(),
            terminal::focus_is_within(&entry.content),
        )
    };
    handle.shutdown();
    let tab_id = tab_id.to_string();
    let generation = generation.clone();
    let old_widget = content.clone();
    terminal::detach_after_repaint(&content, move || {
        finish_terminal_respawn(&tab_id, &generation, &old_widget, focused)
    });
}

fn finish_terminal_respawn(
    tab_id: &str,
    generation: &Rc<()>,
    old_widget: &gtk::Widget,
    previously_focused: bool,
) {
    let Some(internals) = terminal_tab_owner(tab_id) else {
        return;
    };
    let (label, cwd, command, autostart, active, activity, is_ssh) = {
        let tabs = internals.tab_state.borrow();
        let Some(entry) = tabs.tabs.iter().find(|entry| entry.id == tab_id) else {
            return;
        };
        let TabKind::Terminal { state } = &entry.kind else {
            return;
        };
        if !Rc::ptr_eq(&state.generation, generation) || entry.content != *old_widget {
            return;
        }
        (
            entry.title_label.clone(),
            state.cwd.clone(),
            state
                .ssh
                .as_ref()
                .map(|ssh| ssh.command())
                .or_else(|| state.startup_command.as_deref().cloned()),
            state
                .ssh
                .is_none()
                .then(|| state.workspace_autostart.clone())
                .flatten(),
            tabs.active_tab.as_deref() == Some(tab_id),
            entry.activity.clone(),
            state.ssh.is_some(),
        )
    };
    // A click or tab switch while repainting takes precedence over the old
    // surface's focus. Teardown clears its own focus before hiding it.
    let restore_focus = previously_focused
        && active
        && internals
            .pane_outer
            .root()
            .is_some_and(|root| root.focus().is_none());
    let directory = cwd.borrow().clone();
    let term = build_terminal_widget(
        &internals,
        tab_id,
        &label,
        &cwd,
        is_ssh,
        directory.as_deref(),
        terminal::TerminalOptions {
            startup_command: command,
            initial_input: autostart.and_then(|command| {
                let shell_kind = terminal::terminal_autostart_shell_kind()?;
                prepare_workspace_autostart(&command, shell_kind)
            }),
            suppress_initial_focus: true,
            ..Default::default()
        },
    );
    // GTK removal may emit callbacks; never hold the tab-state borrow here.
    terminal::remove_from_stack(old_widget);
    activity.watch_content(&term.root);
    internals.content_stack.add_named(&term.root, Some(tab_id));
    {
        let mut tabs = internals.tab_state.borrow_mut();
        let Some(entry) = tabs.find_tab_mut(tab_id) else {
            return;
        };
        entry.content = term.root;
        if let TabKind::Terminal { state } = &mut entry.kind {
            state.handle = term.handle.clone();
            state.spawned_at = std::time::Instant::now();
            state.generation = Rc::new(());
        }
    }
    term.handle.realize_in_background();
    label.set_tooltip_text(None);
    label.remove_css_class(exit_hold::EXITED_TAB_CSS_CLASS);
    if active {
        internals.content_stack.set_visible_child_name(tab_id);
    }
    if restore_focus {
        term.handle.focus_surface();
    }
}

fn active_terminal_ssh(internals: &Rc<PaneInternals>) -> Option<crate::ssh_session::SshConnection> {
    let tabs = internals.tab_state.borrow();
    let entry = tabs
        .tabs
        .iter()
        .find(|entry| Some(entry.id.as_str()) == tabs.active_tab.as_deref())?;
    match &entry.kind {
        TabKind::Terminal { state } => state.ssh.clone(),
        _ => None,
    }
}

pub fn active_terminal_ssh_for_widget(
    widget: &gtk::Widget,
) -> Option<crate::ssh_session::SshConnection> {
    active_terminal_ssh(&find_pane_internals(widget)?)
}

fn add_terminal_tab_inner(
    internals: &Rc<PaneInternals>,
    working_directory: Option<&str>,
    options: Option<TerminalTabOptions<'_>>,
    activate: bool,
) {
    let tab_id = options
        .as_ref()
        .and_then(|value| value.id.map(|id| id.to_string()))
        .unwrap_or_else(new_tab_id);
    let (tab_btn, title_label, unread_dot, activity) =
        build_tab_button("Terminal", &tab_id, internals);

    let term_cwd = Rc::new(RefCell::new(
        options
            .as_ref()
            .and_then(|value| value.cwd.map(|cwd| cwd.to_string()))
            .or_else(|| working_directory.map(|cwd| cwd.to_string())),
    ));
    let ssh = match options.as_ref() {
        Some(options) => options.ssh.clone(),
        None => active_terminal_ssh(internals).map(|ssh| ssh.new_tab()),
    };
    let restored_agent_command = options
        .as_ref()
        .and_then(|value| value.agent.as_ref())
        .and_then(|agent| agent.resume_command());
    if let Some(command) = restored_agent_command.as_deref() {
        eprintln!(
            "limux: restoring agent terminal surface={}:{} command={}",
            internals.pane_id, tab_id, command
        );
    }
    let suppress_autostart = internals.callbacks.suppress_next_autostart.replace(false);
    let (startup_command, workspace_autostart_command) = select_terminal_commands(
        options
            .as_ref()
            .and_then(|value| value.startup_command.map(str::to_string))
            .or_else(|| internals.callbacks.initial_command.borrow_mut().take())
            .or_else(|| ssh.as_ref().map(|ssh| ssh.command()))
            .or(restored_agent_command),
        internals.callbacks.autostart_command.borrow().clone(),
        suppress_autostart,
    );
    let mut initial_input = None;
    let mut workspace_autostart = None;
    if let Some(command) = workspace_autostart_command.as_deref() {
        if let Some(shell_kind) = terminal::terminal_autostart_shell_kind() {
            eprintln!(
                "limux: running workspace autostart workspace={} surface={}:{}",
                internals.callbacks.workspace_id, internals.pane_id, tab_id
            );
            initial_input = prepare_workspace_autostart(command, shell_kind);
            workspace_autostart = initial_input
                .is_some()
                .then(|| Rc::new(command.to_string()));
        } else {
            eprintln!(
                "limux: skipping workspace autostart for non-shell terminal command workspace={} surface={}:{}",
                internals.callbacks.workspace_id, internals.pane_id, tab_id
            );
        }
    }

    let term = build_terminal_widget(
        internals,
        &tab_id,
        &title_label,
        &term_cwd,
        ssh.is_some(),
        working_directory,
        terminal::TerminalOptions {
            startup_command: startup_command.clone(),
            initial_input,
            ..Default::default()
        },
    );
    let widget = term.root.clone();
    activity.watch_content(&widget);
    internals.content_stack.add_named(&widget, Some(&tab_id));

    {
        let mut ts = internals.tab_state.borrow_mut();
        ts.tabs.push(TabEntry {
            id: tab_id.clone(),
            tab_button: tab_btn,
            title_label: title_label.clone(),
            unread_dot,
            activity,
            content: widget,
            custom_name: options
                .as_ref()
                .and_then(|value| value.custom_name.map(|name| name.to_string())),
            automatic_title: None,
            pinned: options.as_ref().map(|value| value.pinned).unwrap_or(false),
            unread: false,
            manual_unread: false,
            kind: TabKind::Terminal {
                state: Box::new(TerminalTabState {
                    ssh,
                    retry_attempt: 0,
                    spawned_at: std::time::Instant::now(),
                    generation: Rc::new(()),
                    cwd: term_cwd.clone(),
                    handle: term.handle.clone(),
                    startup_command: startup_command.map(Rc::new),
                    workspace_autostart,
                    agent: Rc::new(RefCell::new(
                        options.as_ref().and_then(|value| value.agent.clone()),
                    )),
                }),
            },
        });
    }
    internals.tab_strip.append(
        &internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
            .expect("terminal tab inserted")
            .tab_button,
    );

    if let Some(custom_name) = options.as_ref().and_then(|value| value.custom_name) {
        title_label.set_label(custom_name);
    }
    if options.as_ref().map(|value| value.pinned).unwrap_or(false) {
        if let Some(entry) = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
        {
            apply_pin_visuals(&entry.tab_button, true);
        }
    }

    if activate {
        activate_tab(
            &internals.tab_strip,
            &internals.content_stack,
            &internals.tab_state,
            &tab_id,
        );
        if internals.content_stack.is_mapped() {
            term.handle.focus_surface();
        }
    }
    if options.is_none() {
        (internals.callbacks.on_state_changed)();
    }
}

fn select_terminal_commands(
    restored_agent_command: Option<String>,
    autostart_command: Option<String>,
    suppress_autostart: bool,
) -> (Option<String>, Option<String>) {
    if restored_agent_command.is_some() {
        return (restored_agent_command, None);
    }
    if suppress_autostart {
        return (None, None);
    }
    (None, autostart_command)
}

fn prepare_workspace_autostart(
    command: &str,
    shell_kind: crate::ghostty_config::AutostartShellKind,
) -> Option<String> {
    if command.contains('\0') {
        eprintln!("limux: workspace autostart contains a NUL byte; refusing to run it");
        return None;
    }

    let script_path = create_workspace_autostart_script(command, shell_kind)?;
    workspace_autostart_initial_input(&script_path, shell_kind)
}

fn autostart_script_extension(
    shell_kind: crate::ghostty_config::AutostartShellKind,
) -> &'static str {
    match shell_kind {
        crate::ghostty_config::AutostartShellKind::Posix => "sh",
        crate::ghostty_config::AutostartShellKind::Fish => "fish",
        crate::ghostty_config::AutostartShellKind::Nushell => "nu",
    }
}

fn is_usable_autostart_runtime_dir(
    dir: &Path,
    flatpak_id: Option<&std::ffi::OsStr>,
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
) -> bool {
    if flatpak_id.is_none_or(|id| id != crate::APP_ID) {
        return true;
    }
    xdg_runtime_dir
        .filter(|xdg| !xdg.is_empty())
        .map(Path::new)
        .is_some_and(|xdg| xdg.is_absolute() && dir.starts_with(xdg.join("limux")))
}

fn create_workspace_autostart_script(
    command: &str,
    shell_kind: crate::ghostty_config::AutostartShellKind,
) -> Option<PathBuf> {
    static NEXT_AUTOSTART_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let dir = match limux_control::socket_path::ensure_private_runtime_dir() {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("limux: failed to prepare private autostart runtime directory: {error}");
            return None;
        }
    };
    if !is_usable_autostart_runtime_dir(
        &dir,
        std::env::var_os("FLATPAK_ID").as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
    ) {
        eprintln!(
            "limux: refusing fallback autostart directory {} inside Flatpak because XDG_RUNTIME_DIR/limux is required for the host shell",
            dir.display()
        );
        return None;
    }

    let ext = autostart_script_extension(shell_kind);
    let pid = std::process::id();
    for _ in 0..1024_u16 {
        let seq = NEXT_AUTOSTART_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("workspace-autostart-{pid}-{seq}.{ext}"));
        let Some(script) = workspace_autostart_script(command, &path, shell_kind) else {
            eprintln!("limux: workspace autostart path is not valid UTF-8");
            return None;
        };
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        match file {
            Ok(mut file) => {
                if let Err(error) = file.write_all(script.as_bytes()) {
                    let _ = std::fs::remove_file(&path);
                    eprintln!("limux: failed to write workspace autostart script: {error}");
                    return None;
                }
                return Some(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                eprintln!("limux: failed to create workspace autostart script: {error}");
                return None;
            }
        }
    }

    eprintln!("limux: failed to allocate a unique workspace autostart script path");
    None
}

fn workspace_autostart_script(
    command: &str,
    script_path: &Path,
    shell_kind: crate::ghostty_config::AutostartShellKind,
) -> Option<String> {
    let script_path = script_path.to_str()?;
    Some(match shell_kind {
        crate::ghostty_config::AutostartShellKind::Posix => format!(
            "#!/bin/sh\nrm -f -- {}\n{command}\n",
            shell_quote(script_path)
        ),
        crate::ghostty_config::AutostartShellKind::Fish => format!(
            "#!/usr/bin/env fish\ncommand rm -f -- {}\n{command}\n",
            fish_quote(script_path)
        ),
        crate::ghostty_config::AutostartShellKind::Nushell => {
            format!("^rm -f -- {}\n{command}\n", nushell_quote(script_path))
        }
    })
}

fn workspace_autostart_initial_input(
    script_path: &Path,
    shell_kind: crate::ghostty_config::AutostartShellKind,
) -> Option<String> {
    let script_path = script_path.to_str()?;
    // Only the private script path enters terminal input. The configured
    // autostart text stays out of shell history and scrollback, while Ghostty's
    // configured interactive shell remains untouched.
    Some(match shell_kind {
        crate::ghostty_config::AutostartShellKind::Posix => {
            format!(". {}\n", shell_quote(script_path))
        }
        crate::ghostty_config::AutostartShellKind::Fish => {
            format!("source {}\n", fish_quote(script_path))
        }
        crate::ghostty_config::AutostartShellKind::Nushell => {
            format!("source {}\n", nushell_quote(script_path))
        }
    })
}

fn is_safe_shell_bareword(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte))
}

pub(crate) fn shell_quote(value: &str) -> String {
    if is_safe_shell_bareword(value) {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn fish_quote(value: &str) -> String {
    if is_safe_shell_bareword(value) {
        value.to_string()
    } else {
        let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
        format!("'{escaped}'")
    }
}

fn nushell_quote(value: &str) -> String {
    if is_safe_shell_bareword(value) {
        value.to_string()
    } else {
        let mut escaped = String::with_capacity(value.len() + 2);
        escaped.push('"');
        for ch in value.chars() {
            match ch {
                '\\' => escaped.push_str("\\\\"),
                '"' => escaped.push_str("\\\""),
                '\n' => escaped.push_str("\\n"),
                '\r' => escaped.push_str("\\r"),
                '\t' => escaped.push_str("\\t"),
                _ => escaped.push(ch),
            }
        }
        escaped.push('"');
        escaped
    }
}

fn add_browser_tab_inner(
    internals: &Rc<PaneInternals>,
    options: Option<BrowserTabOptions<'_>>,
    activate: bool,
) {
    let tab_id = options
        .as_ref()
        .and_then(|value| value.id.map(|id| id.to_string()))
        .unwrap_or_else(new_tab_id);
    let saved_uri = Rc::new(RefCell::new(
        options
            .as_ref()
            .and_then(|value| value.uri.map(|uri| uri.to_string())),
    ));
    let callbacks = Rc::new(RefCell::new(internals.callbacks.clone()));
    let (widget, title, handles) = create_browser_widget(
        options.as_ref().and_then(|value| value.uri),
        saved_uri.clone(),
        callbacks.clone(),
    );

    let (tab_btn, title_label, unread_dot, activity) = build_tab_button(&title, &tab_id, internals);

    internals.content_stack.add_named(&widget, Some(&tab_id));

    {
        let mut ts = internals.tab_state.borrow_mut();
        ts.tabs.push(TabEntry {
            id: tab_id.clone(),
            tab_button: tab_btn,
            title_label: title_label.clone(),
            unread_dot,
            activity,
            content: widget,
            custom_name: options
                .as_ref()
                .and_then(|value| value.custom_name.map(|name| name.to_string())),
            automatic_title: Some(title),
            pinned: options.as_ref().map(|value| value.pinned).unwrap_or(false),
            unread: false,
            manual_unread: false,
            kind: TabKind::Browser {
                state: BrowserTabState {
                    uri: saved_uri.clone(),
                    handles: handles.clone(),
                    callbacks: callbacks.clone(),
                },
            },
        });
    }
    #[cfg(feature = "webkit")]
    if let BrowserHandles::Pending(pending) = handles {
        register_pending_browser_upgrade(
            &tab_id,
            Rc::downgrade(internals),
            pending,
            saved_uri,
            callbacks,
        );
    }
    internals.tab_strip.append(
        &internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
            .expect("browser tab inserted")
            .tab_button,
    );

    if let Some(custom_name) = options.as_ref().and_then(|value| value.custom_name) {
        title_label.set_label(custom_name);
    }
    if options.as_ref().map(|value| value.pinned).unwrap_or(false) {
        if let Some(entry) = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
        {
            apply_pin_visuals(&entry.tab_button, true);
        }
    }

    if activate {
        activate_tab(
            &internals.tab_strip,
            &internals.content_stack,
            &internals.tab_state,
            &tab_id,
        );
    }
    if options.is_none() {
        (internals.callbacks.on_state_changed)();
    }
}

fn add_keybind_editor_tab_inner(
    internals: &Rc<PaneInternals>,
    input: KeybindsTabInput<'_>,
    activate: bool,
) {
    let tab_id = input
        .options
        .as_ref()
        .and_then(|value| value.id.map(|id| id.to_string()))
        .unwrap_or_else(new_tab_id);

    let (tab_btn, title_label, unread_dot, activity) =
        build_tab_button("Keybinds", &tab_id, internals);

    let widget = keybind_editor::build_keybind_editor(&input.shortcuts, input.on_capture);
    internals.content_stack.add_named(&widget, Some(&tab_id));

    {
        let mut ts = internals.tab_state.borrow_mut();
        ts.tabs.push(TabEntry {
            id: tab_id.clone(),
            tab_button: tab_btn,
            title_label: title_label.clone(),
            unread_dot,
            activity,
            content: widget,
            custom_name: input
                .options
                .as_ref()
                .and_then(|value| value.custom_name.map(|name| name.to_string())),
            automatic_title: None,
            pinned: input
                .options
                .as_ref()
                .map(|value| value.pinned)
                .unwrap_or(false),
            unread: false,
            manual_unread: false,
            kind: TabKind::Keybinds,
        });
    }
    internals.tab_strip.append(
        &internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
            .expect("keybinds tab inserted")
            .tab_button,
    );

    if let Some(custom_name) = input.options.as_ref().and_then(|value| value.custom_name) {
        title_label.set_label(custom_name);
    }
    if input
        .options
        .as_ref()
        .map(|value| value.pinned)
        .unwrap_or(false)
    {
        if let Some(entry) = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
        {
            apply_pin_visuals(&entry.tab_button, true);
        }
    }

    if activate {
        activate_tab(
            &internals.tab_strip,
            &internals.content_stack,
            &internals.tab_state,
            &tab_id,
        );
    }
    if input.options.is_none() {
        (internals.callbacks.on_state_changed)();
    }
}

// Public wrappers for keyboard shortcut use
#[allow(dead_code)]
pub fn add_terminal_tab_to_pane(pane_widget: &gtk::Widget) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        let dir = active_tab_working_directory(pane_widget)
            .or_else(|| internals.working_directory.borrow().clone());
        add_terminal_tab_inner(&internals, dir.as_deref(), None, true);
    }
}

pub fn add_terminal_tab_to_pane_in_directory(pane_widget: &gtk::Widget, directory: Option<&str>) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        add_terminal_tab_inner(&internals, directory, None, true);
    }
}

pub fn add_terminal_tab_to_pane_with_command(
    pane_widget: &gtk::Widget,
    directory: Option<&str>,
    command: &str,
) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        let dir = directory
            .map(str::to_string)
            .or_else(|| internals.working_directory.borrow().clone());
        add_terminal_tab_inner(
            &internals,
            dir.as_deref(),
            Some(TerminalTabOptions {
                id: None,
                custom_name: None,
                pinned: false,
                cwd: dir.as_deref(),
                agent: None,
                ssh: None,
                startup_command: Some(command),
            }),
            true,
        );
        (internals.callbacks.on_state_changed)();
    }
}

#[allow(dead_code)]
pub fn add_browser_tab_to_pane(pane_widget: &gtk::Widget) {
    add_browser_tab_to_pane_with_uri(pane_widget, None);
}

#[allow(dead_code)]
pub fn add_browser_tab_to_pane_with_uri(pane_widget: &gtk::Widget, uri: Option<&str>) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        let options = uri.map(|uri| BrowserTabOptions {
            id: None,
            custom_name: None,
            pinned: false,
            uri: Some(uri),
        });
        add_browser_tab_inner(&internals, options, true);
        if uri.is_some() {
            (internals.callbacks.on_state_changed)();
        }
    }
}

pub fn add_keybind_editor_tab_to_pane(
    pane_widget: &gtk::Widget,
    shortcuts: Rc<ResolvedShortcutConfig>,
    on_capture: Rc<PaneShortcutCaptureCallback>,
) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        // Its own statement: an `if let` would keep the tab state borrowed
        // while `activate_tab` changes it.
        let existing_id = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| matches!(entry.kind, TabKind::Keybinds))
            .map(|entry| entry.id.clone());
        if let Some(existing_id) = existing_id {
            activate_tab(
                &internals.tab_strip,
                &internals.content_stack,
                &internals.tab_state,
                &existing_id,
            );
            (internals.callbacks.on_state_changed)();
            return;
        }

        add_keybind_editor_tab_inner(
            &internals,
            KeybindsTabInput {
                shortcuts,
                on_capture,
                options: None,
            },
            true,
        );
    }
}

pub fn refresh_shortcut_tooltips(pane_widget: &gtk::Widget, shortcuts: &ResolvedShortcutConfig) {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return;
    };

    internals
        .new_terminal_button
        .set_tooltip_text(Some(&pane_action_tooltip(
            shortcuts,
            "New terminal tab",
            Some(ShortcutId::NewTerminal),
        )));
    internals
        .split_right_button
        .set_tooltip_text(Some(&pane_action_tooltip(
            shortcuts,
            "Split right",
            Some(ShortcutId::SplitRight),
        )));
    internals
        .split_down_button
        .set_tooltip_text(Some(&pane_action_tooltip(
            shortcuts,
            "Split down",
            Some(ShortcutId::SplitDown),
        )));
    internals
        .close_pane_button
        .set_tooltip_text(Some(&pane_action_tooltip(
            shortcuts,
            "Close pane",
            Some(ShortcutId::CloseFocusedPane),
        )));
}

pub fn snapshot_pane_state(pane_widget: &gtk::Widget) -> Option<PaneState> {
    let internals = find_pane_internals(pane_widget)?;
    let ts = internals.tab_state.borrow();
    if ts.tabs.is_empty() {
        let id = internals.empty_tab_id.get_or_init(new_tab_id);
        return Some(PaneState {
            pane_id: Some(internals.pane_id),
            active_tab_id: Some(id.clone()),
            tabs: vec![SavedTabState::terminal(id, None)],
        });
    }
    let tabs = ts
        .tabs
        .iter()
        .map(|entry| {
            let content = match &entry.kind {
                TabKind::Terminal { state } => {
                    if state.agent.borrow().as_ref().is_some_and(|agent| {
                        crate::layout_state::is_cached_ended_agent_binding(
                            agent.kind,
                            &agent.session_id,
                            &entry.id,
                        )
                    }) {
                        *state.agent.borrow_mut() = None;
                    }
                    TabContentState::Terminal {
                        cwd: state.cwd.borrow().clone(),
                        agent: state.agent.borrow().clone(),
                        ssh: state.ssh.clone().map(Box::new),
                    }
                }
                TabKind::Browser { state } => TabContentState::Browser {
                    uri: state.uri.borrow().clone(),
                },
                TabKind::Keybinds => TabContentState::Keybinds {},
            };
            SavedTabState {
                id: entry.id.clone(),
                custom_name: entry.custom_name.clone(),
                pinned: entry.pinned,
                content,
            }
        })
        .collect();
    Some(PaneState {
        pane_id: Some(internals.pane_id),
        active_tab_id: ts.active_tab.clone(),
        tabs,
    })
}

fn find_pane_internals(pane_widget: &gtk::Widget) -> Option<Rc<PaneInternals>> {
    let outer = pane_widget.downcast_ref::<gtk::Box>()?;
    unsafe {
        outer
            .data::<Rc<PaneInternals>>("limux-pane-internals")
            .map(|ptr| ptr.as_ref().clone())
    }
}

/// Returns the leading slot (at the very start of the pane header) so the
/// outer app can place widgets there (e.g. a dock toggle). The box stays
/// empty by default.
pub fn pane_leading_box(pane_widget: &gtk::Widget) -> Option<gtk::Box> {
    find_pane_internals(pane_widget).map(|internals| internals.leading_box.clone())
}

/// A pane that has not been closed: `retire_pane` drops its internals but
/// leaves the widget in the old tree until the next frame.
pub fn is_live_pane(widget: &gtk::Widget) -> bool {
    find_pane_internals(widget).is_some()
}

pub fn is_pane_widget(widget: &gtk::Widget) -> bool {
    let Some(container) = widget.downcast_ref::<gtk::Box>() else {
        return false;
    };

    let mut child = container.first_child();
    while let Some(current) = child {
        if current.has_css_class("limux-pane-header") {
            return true;
        }
        // The header can be wrapped in a WindowHandle (used so empty space in
        // the header drags the window); look through it for the real header.
        if let Some(handle) = current.downcast_ref::<gtk::WindowHandle>() {
            if let Some(inner) = handle.child() {
                if inner.has_css_class("limux-pane-header") {
                    return true;
                }
            }
        }
        child = current.next_sibling();
    }

    false
}

pub fn tab_title(pane_widget: &gtk::Widget, tab_id: &str) -> Option<String> {
    let internals = find_pane_internals(pane_widget)?;
    let tab_state = internals.tab_state.borrow();
    let entry = tab_state.tabs.iter().find(|entry| entry.id == tab_id)?;
    Some(entry.title_label.label().to_string())
}

pub fn tab_working_directory(pane_widget: &gtk::Widget, tab_id: &str) -> Option<String> {
    let internals = find_pane_internals(pane_widget)?;
    let tab_state = internals.tab_state.borrow();
    let entry = tab_state.tabs.iter().find(|entry| entry.id == tab_id)?;
    match &entry.kind {
        TabKind::Terminal { state } => state.cwd.borrow().clone(),
        TabKind::Browser { .. } | TabKind::Keybinds => None,
    }
}

pub fn active_tab_working_directory(pane_widget: &gtk::Widget) -> Option<String> {
    let tab_id = active_tab_in_pane(pane_widget)?;
    tab_working_directory(pane_widget, &tab_id)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaneSummary {
    pub pane_id: u32,
    pub surface_count: usize,
    pub active_surface_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SurfaceSummary {
    pub pane_id: u32,
    pub tab_id: String,
    pub surface_id: String,
    pub title: String,
    pub kind: String,
    pub selected: bool,
    pub cwd: Option<String>,
    pub uri: Option<String>,
}

fn pane_internals_for_root(root: &gtk::Widget) -> Vec<Rc<PaneInternals>> {
    let mut panes = PANE_REGISTRY.with(|registry| {
        registry
            .borrow()
            .values()
            .filter_map(|weak| weak.upgrade())
            .filter(|internals| {
                let pane_widget: &gtk::Widget = internals.pane_outer.upcast_ref();
                (pane_widget == root && pane_widget.get_visible())
                    || crate::split_tree::is_visible_within_root(pane_widget, root)
            })
            .collect::<Vec<_>>()
    });
    panes.sort_by_key(|internals| internals.pane_id);
    panes
}

/// Direct lookup of a live terminal handle by tab id across panes belonging to
/// matching workspaces via the pane registry, avoiding full workspace tree
/// walks and vector clones.
pub fn terminal_handle_by_tab_id_in_workspaces(
    tab_id: &str,
    matches_workspace: impl Fn(&str) -> bool,
) -> Option<terminal::TerminalHandle> {
    PANE_REGISTRY.with(|registry| {
        for weak in registry.borrow().values() {
            let Some(internals) = weak.upgrade() else {
                continue;
            };
            if !matches_workspace(&internals.callbacks.workspace_id) {
                continue;
            }
            let tab_state = internals.tab_state.borrow();
            if let Some(TabKind::Terminal { state }) = tab_state
                .tabs
                .iter()
                .find(|entry| entry.id == tab_id)
                .map(|entry| &entry.kind)
            {
                return Some(state.handle.clone());
            }
        }
        None
    })
}

/// Every tab of the workspace `surface_hint` names, ranked by how it names it;
/// only terminal tabs when `terminals_only`.
pub fn tab_candidates_for_workspace(
    workspace_id: &str,
    surface_hint: &str,
    terminals_only: bool,
) -> Vec<(SurfaceHintMatch, u32, String)> {
    let mut candidates = Vec::new();
    PANE_REGISTRY.with(|registry| {
        for weak in registry.borrow().values() {
            let Some(internals) = weak.upgrade() else {
                continue;
            };
            if internals.callbacks.workspace_id != workspace_id {
                continue;
            }
            let pane_id = internals.pane_id;
            for entry in &internals.tab_state.borrow().tabs {
                if terminals_only && !matches!(entry.kind, TabKind::Terminal { .. }) {
                    continue;
                }
                if let Some(rank) = surface_hint_match(pane_id, &entry.id, surface_hint) {
                    candidates.push((rank, pane_id, entry.id.clone()));
                }
            }
        }
    });
    candidates
}

/// Single-pass lookup across all workspaces in `workspace_indices`, avoiding
/// O(W * P_total) scans of `PANE_REGISTRY` when resolving unscoped surface hints.
pub fn tab_candidates_across_workspaces(
    workspace_indices: &std::collections::HashMap<&str, usize>,
    surface_hint: &str,
    terminals_only: bool,
) -> Vec<(SurfaceHintMatch, usize, u32, String)> {
    PANE_REGISTRY.with(|registry| {
        let mut candidates = Vec::new();
        for weak in registry.borrow().values() {
            let Some(internals) = weak.upgrade() else {
                continue;
            };
            let Some(&workspace_index) =
                workspace_indices.get(internals.callbacks.workspace_id.as_str())
            else {
                continue;
            };
            let pane_id = internals.pane_id;
            for entry in &internals.tab_state.borrow().tabs {
                if terminals_only && !matches!(entry.kind, TabKind::Terminal { .. }) {
                    continue;
                }
                if let Some(rank) = surface_hint_match(pane_id, &entry.id, surface_hint) {
                    candidates.push((rank, workspace_index, pane_id, entry.id.clone()));
                }
            }
        }
        candidates
    })
}

pub fn mark_tab_unread_in_workspace(
    workspace_id: &str,
    pane_id: u32,
    tab_id: &str,
) -> Option<bool> {
    let internals = lookup_pane_internals(pane_id)?;
    if internals.callbacks.workspace_id != workspace_id {
        return None;
    }
    let mut tab_state = internals.tab_state.borrow_mut();
    let entry = tab_state.find_tab_mut(tab_id)?;
    Some(set_tab_unread(entry, true))
}

pub fn tab_is_visible_in_workspace(
    workspace_id: &str,
    root: &gtk::Widget,
    pane_id: u32,
    tab_id: &str,
) -> bool {
    lookup_pane_internals(pane_id).is_some_and(|internals| {
        internals.callbacks.workspace_id == workspace_id
            && crate::split_tree::is_visible_within_root(internals.pane_outer.upcast_ref(), root)
            && internals.tab_state.borrow().active_tab.as_deref() == Some(tab_id)
    })
}

pub fn clear_active_tab_unread_in_root(root: &gtk::Widget) -> bool {
    let mut changed = false;
    for internals in pane_internals_for_root(root) {
        let active_tab = internals.tab_state.borrow().active_tab.clone();
        if let Some(tab_id) = active_tab {
            changed |= clear_tab_unread(&internals.tab_state, &tab_id);
        }
    }
    changed
}

pub fn clear_active_tab_unread_in_root_if_not_manual(root: &gtk::Widget) -> bool {
    let mut changed = false;
    for internals in pane_internals_for_root(root) {
        let active_tab = internals.tab_state.borrow().active_tab.clone();
        if let Some(tab_id) = active_tab {
            changed |= clear_tab_unread_if_not_manual(&internals.tab_state, &tab_id);
        }
    }
    changed
}

pub fn clear_all_tabs_unread_in_root(root: &gtk::Widget) -> bool {
    let mut changed = false;
    for internals in pane_internals_for_root(root) {
        let tab_ids: Vec<String> = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .filter(|entry| entry.unread)
            .map(|entry| entry.id.clone())
            .collect();
        for tab_id in tab_ids {
            changed |= clear_tab_unread(&internals.tab_state, &tab_id);
        }
    }
    changed
}

pub fn mark_active_tab_manual_unread_in_root(root: &gtk::Widget) -> bool {
    let mut changed = false;
    for internals in pane_internals_for_root(root) {
        let active_tab = internals.tab_state.borrow().active_tab.clone().or_else(|| {
            internals
                .tab_state
                .borrow()
                .tabs
                .first()
                .map(|e| e.id.clone())
        });
        if let Some(tab_id) = active_tab {
            if let Some(entry) = internals.tab_state.borrow_mut().find_tab_mut(&tab_id) {
                changed |= set_tab_manual_unread(entry, true);
                break;
            }
        }
    }
    changed
}

pub fn workspace_has_unread_tabs(workspace_id: &str) -> bool {
    PANE_REGISTRY.with(|registry| {
        registry.borrow().values().any(|weak| {
            weak.upgrade().is_some_and(|internals| {
                internals.callbacks.workspace_id == workspace_id
                    && internals
                        .tab_state
                        .borrow()
                        .tabs
                        .iter()
                        .any(|entry| entry.unread)
            })
        })
    })
}

fn pane_summary_from_internals(internals: &PaneInternals) -> PaneSummary {
    let pane_id = internals.pane_id;
    let tab_state = internals.tab_state.borrow();
    let active_surface_id = tab_state
        .active_tab
        .as_deref()
        .map(|tab_id| composite_surface_id(pane_id, tab_id))
        .or_else(|| {
            tab_state
                .tabs
                .first()
                .map(|entry| composite_surface_id(pane_id, &entry.id))
        });
    PaneSummary {
        pane_id,
        surface_count: tab_state.tabs.len(),
        active_surface_id,
    }
}

pub fn pane_summary_for_widget(pane_widget: &gtk::Widget) -> Option<PaneSummary> {
    let internals = find_pane_internals(pane_widget)?;
    Some(pane_summary_from_internals(&internals))
}

pub fn pane_summaries_for_widgets(pane_widgets: &[gtk::Widget]) -> Vec<PaneSummary> {
    pane_widgets
        .iter()
        .filter_map(pane_summary_for_widget)
        .collect()
}

pub fn pane_summaries_for_root(root: &gtk::Widget) -> Vec<PaneSummary> {
    pane_internals_for_root(root)
        .into_iter()
        .map(|internals| pane_summary_from_internals(&internals))
        .collect()
}

#[allow(dead_code)]
pub(crate) fn pane_widget_for_root(root: &gtk::Widget, pane_id: u32) -> Option<gtk::Widget> {
    let internals = lookup_pane_internals(pane_id)?;
    crate::split_tree::is_visible_within_root(internals.pane_outer.upcast_ref(), root)
        .then(|| internals.pane_outer.clone().upcast())
}

/// Includes panes temporarily hidden in-place by zoom.
pub(crate) fn pane_widget_for_workspace(workspace_id: &str, pane_id: u32) -> Option<gtk::Widget> {
    let internals = lookup_pane_internals(pane_id)?;
    (internals.callbacks.workspace_id == workspace_id)
        .then(|| internals.pane_outer.clone().upcast())
}

fn surface_summaries_from_internals(internals: &PaneInternals) -> Vec<SurfaceSummary> {
    let pane_id = internals.pane_id;
    let tab_state = internals.tab_state.borrow();
    let active_tab = tab_state.active_tab.as_deref();
    let mut surfaces = tab_state
        .tabs
        .iter()
        .map(|entry| {
            let selected = active_tab
                .map(|current| current == entry.id)
                .unwrap_or_else(|| {
                    tab_state
                        .tabs
                        .first()
                        .is_some_and(|first| first.id == entry.id)
                });
            let (kind, cwd, uri) = match &entry.kind {
                TabKind::Terminal { state } => {
                    ("terminal".to_string(), state.cwd.borrow().clone(), None)
                }
                TabKind::Browser { state } => {
                    ("browser".to_string(), None, state.uri.borrow().clone())
                }
                TabKind::Keybinds => ("keybinds".to_string(), None, None),
            };
            SurfaceSummary {
                pane_id,
                tab_id: entry.id.clone(),
                surface_id: composite_surface_id(pane_id, &entry.id),
                title: entry.title_label.label().to_string(),
                kind,
                selected,
                cwd,
                uri,
            }
        })
        .collect::<Vec<_>>();
    surfaces.sort_by(|left, right| {
        right
            .selected
            .cmp(&left.selected)
            .then_with(|| left.surface_id.cmp(&right.surface_id))
    });
    surfaces
}

pub fn surface_summaries_for_widgets(pane_widgets: &[gtk::Widget]) -> Vec<SurfaceSummary> {
    let mut surfaces = Vec::new();
    for widget in pane_widgets {
        if let Some(internals) = find_pane_internals(widget) {
            surfaces.extend(surface_summaries_from_internals(&internals));
        }
    }
    surfaces
}

pub fn surface_summaries_for_root(root: &gtk::Widget) -> Vec<SurfaceSummary> {
    let mut surfaces = Vec::new();
    for internals in pane_internals_for_root(root) {
        surfaces.extend(surface_summaries_from_internals(&internals));
    }
    surfaces
}

pub fn active_pane_and_tab_id(pane_widget: &gtk::Widget) -> Option<(u32, String)> {
    let internals = find_pane_internals(pane_widget)?;
    let tab_state = internals.tab_state.borrow();
    let tab_id = tab_state
        .active_tab
        .clone()
        .or_else(|| tab_state.tabs.first().map(|entry| entry.id.clone()))?;
    Some((internals.pane_id, tab_id))
}

pub fn active_surface_summary(pane_widget: &gtk::Widget) -> Option<SurfaceSummary> {
    let internals = find_pane_internals(pane_widget)?;
    let pane_id = internals.pane_id;
    let tab_state = internals.tab_state.borrow();
    let active_id = tab_state
        .active_tab
        .clone()
        .or_else(|| tab_state.tabs.first().map(|entry| entry.id.clone()))?;
    let entry = tab_state.tabs.iter().find(|entry| entry.id == active_id)?;
    let (kind, cwd, uri) = match &entry.kind {
        TabKind::Terminal { state } => ("terminal".to_string(), state.cwd.borrow().clone(), None),
        TabKind::Browser { state } => ("browser".to_string(), None, state.uri.borrow().clone()),
        TabKind::Keybinds => ("keybinds".to_string(), None, None),
    };
    Some(SurfaceSummary {
        pane_id,
        tab_id: entry.id.clone(),
        surface_id: composite_surface_id(pane_id, &entry.id),
        title: entry.title_label.label().to_string(),
        kind,
        selected: true,
        cwd,
        uri,
    })
}

/// The first terminal under `root`.
pub fn terminal_handle_for_root(root: &gtk::Widget) -> Option<(String, terminal::TerminalHandle)> {
    pane_internals_for_root(root)
        .into_iter()
        .find_map(|internals| {
            let pane_widget: gtk::Widget = internals.pane_outer.clone().upcast();
            terminal_handle_for_surface(&pane_widget, None)
        })
}

pub fn move_tab_to_pane(
    source_pane: &gtk::Widget,
    tab_id: &str,
    target_pane: &gtk::Widget,
) -> bool {
    let Some(source) = find_pane_internals(source_pane) else {
        return false;
    };
    let Some(target) = find_pane_internals(target_pane) else {
        return false;
    };
    let insert_idx = target.tab_state.borrow().tabs.len();
    transfer_tab_between_panes(&source, &target, tab_id, insert_idx)
}

pub fn focused_shortcut_target(pane_widget: &gtk::Widget) -> FocusedShortcutTarget {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return FocusedShortcutTarget::None;
    };

    let target = {
        let tab_state = internals.tab_state.borrow();
        let Some(active_id) = tab_state.active_tab.as_deref() else {
            return FocusedShortcutTarget::None;
        };
        match tab_state.tabs.iter().find(|entry| entry.id == active_id) {
            Some(TabEntry {
                kind: TabKind::Terminal { state },
                ..
            }) => FocusedShortcutTarget::Terminal(TerminalShortcutTarget {
                handle: state.handle.clone(),
            }),
            Some(TabEntry {
                kind: TabKind::Browser { state },
                ..
            }) => FocusedShortcutTarget::Browser(BrowserShortcutTarget {
                uri: state.uri.clone(),
                handles: state.handles.clone(),
                callbacks: state.callbacks.clone(),
            }),
            Some(TabEntry {
                kind: TabKind::Keybinds,
                ..
            }) => FocusedShortcutTarget::Keybinds,
            None => FocusedShortcutTarget::None,
        }
    };

    target
}

fn apply_pin_visuals(tab_button: &gtk::Box, pinned: bool) {
    if let Some(close_widget) = tab_button.last_child() {
        close_widget.set_visible(!pinned);
    }
    if let Some(inner_box) = tab_button
        .first_child()
        .and_then(|child| child.downcast::<gtk::Box>().ok())
    {
        if let Some(pin_icon) = inner_box
            .first_child()
            .and_then(|child| child.downcast::<gtk::Label>().ok())
        {
            pin_icon.set_label(if pinned { "📌" } else { "" });
            pin_icon.set_visible(pinned);
        }
    }
}

// ---------------------------------------------------------------------------
// Tab activation / removal
// ---------------------------------------------------------------------------

fn queue_active_tab_reveal(tab_strip: &gtk::Box, tab_state: &Rc<RefCell<TabState>>) {
    {
        let mut state = tab_state.borrow_mut();
        if state.reveal_queued {
            return;
        }
        state.reveal_queued = true;
    }
    let tab_state = Rc::downgrade(tab_state);
    // Reordering can leave the old allocation until the next frame's layout.
    tab_strip.add_tick_callback(move |tab_strip, _| {
        let tab_strip = tab_strip.downgrade();
        let tab_state = tab_state.clone();
        glib::idle_add_local_once(move || {
            let (Some(tab_strip), Some(tab_state)) = (tab_strip.upgrade(), tab_state.upgrade())
            else {
                return;
            };
            tab_state.borrow_mut().reveal_queued = false;
            let Some(scroller) = tab_strip
                .ancestor(gtk::ScrolledWindow::static_type())
                .and_downcast::<gtk::ScrolledWindow>()
            else {
                return;
            };
            let Some(content) = tab_strip.parent() else {
                return;
            };
            let bounds = {
                let state = tab_state.borrow();
                state
                    .tabs
                    .iter()
                    .find(|tab| Some(tab.id.as_str()) == state.active_tab.as_deref())
                    .and_then(|tab| tab.tab_button.compute_bounds(&content))
            };
            if let Some(bounds) = bounds.filter(|bounds| bounds.width() > 0.0) {
                let adjustment = scroller.hadjustment();
                if adjustment.page_size() > 0.0 {
                    let left = bounds.x() as f64;
                    let right = left + bounds.width() as f64;
                    let value = adjustment
                        .value()
                        .max(right - adjustment.page_size())
                        .min(left);
                    // Cancel any focus-scroll animation left by the previous tab.
                    adjustment.set_value(value);
                }
            }
        });
        glib::ControlFlow::Break
    });
}

fn activate_tab(
    tab_strip: &gtk::Box,
    content_stack: &gtk::Stack,
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
) {
    activate_tab_with_focus(tab_strip, content_stack, tab_state, tab_id, true);
}

fn activate_tab_with_focus(
    tab_strip: &gtk::Box,
    content_stack: &gtk::Stack,
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    focus: bool,
) {
    let (focus_target, has_content_child, needs_stack_switch) = {
        let mut ts = tab_state.borrow_mut();
        let was_active = ts.active_tab.as_deref() == Some(tab_id);
        let tab_button_already_active = was_active
            && ts
                .tabs
                .iter()
                .find(|entry| entry.id == tab_id)
                .is_some_and(|entry| entry.tab_button.has_css_class("limux-tab-active"));
        if !was_active {
            ts.active_tab = Some(tab_id.to_string());
        }

        // Update visual state on tabs only when selection or active CSS class changed.
        if !tab_button_already_active {
            for entry in &ts.tabs {
                if entry.id == tab_id {
                    if !entry.tab_button.has_css_class("limux-tab-active") {
                        entry.tab_button.add_css_class("limux-tab-active");
                    }
                } else if entry.tab_button.has_css_class("limux-tab-active") {
                    entry.tab_button.remove_css_class("limux-tab-active");
                }
            }
        }

        let focus_target = if focus {
            ts.tabs
                .iter()
                .find(|entry| entry.id == tab_id)
                .map(TabFocusTarget::from_entry)
        } else {
            None
        };

        let has_content_child = content_stack.child_by_name(tab_id).is_some();
        let needs_stack_switch =
            has_content_child && content_stack.visible_child_name().as_deref() != Some(tab_id);
        (focus_target, has_content_child, needs_stack_switch)
        // `ts` (the RefCell borrow_mut guard) is dropped here, before we touch
        // content_stack. set_visible_child_name() synchronously fires GTK
        // unmap/map signals (hover-out on the old surface, etc.), and those
        // handlers can re-enter tab_state.borrow() (e.g. tab_rename_active).
        // Holding the mutable borrow across that call caused a double-borrow
        // panic on rapid repeated tab switches (Ctrl+Tab x2-4 fast).
    };

    if needs_stack_switch {
        content_stack.set_visible_child_name(tab_id);
    }
    queue_active_tab_reveal(tab_strip, tab_state);

    // Content still on its way from another pane gets focus when it arrives.
    if let Some(target) = focus_target.filter(|_| has_content_child) {
        // Mouse-initiated tab switches can leave focus on the click target if we
        // refocus synchronously. Deferring to the next idle tick makes the newly
        // active surface or webview the final focus owner.
        let content_stack = content_stack.clone();
        glib::idle_add_local_once(move || {
            // GTK would also focus a tab nobody can see, in a hidden workspace
            // or behind a zoomed pane.
            if content_stack.is_mapped() {
                target.focus();
            }
        });
    }
}

fn remove_tab(
    tab_strip: &gtk::Box,
    content_stack: &gtk::Stack,
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    callbacks: &Rc<PaneCallbacks>,
    pane_outer: &gtk::Box,
    empty_reason: PaneEmptyReason,
) {
    commit_active_tab_rename(tab_state);

    // A tab that closes in a pane the user is not in must not take the keyboard.
    let takes_focus = crate::terminal::focus_is_within(pane_outer.upcast_ref())
        || pane_outer.root().is_some_and(|root| root.focus().is_none());

    let (entry, removed_was_unread, closed_terminal, new_id, was_active) = {
        let mut ts = tab_state.borrow_mut();
        let Some(idx) = ts.tabs.iter().position(|e| e.id == tab_id) else {
            return;
        };
        let entry = ts.tabs.remove(idx);
        let removed_was_unread = entry.unread;
        let closed_terminal = matches!(&entry.kind, TabKind::Terminal { .. });
        let was_active = ts.active_tab.as_deref() == Some(tab_id);
        let new_id = if ts.tabs.is_empty() {
            None
        } else {
            Some(ts.tabs[idx.min(ts.tabs.len() - 1)].id.clone())
        };
        (
            entry,
            removed_was_unread,
            closed_terminal,
            new_id,
            was_active,
        )
    };

    entry.prepare_for_removal();
    tab_strip.remove(&entry.tab_button);

    let Some(new_id) = new_id else {
        if removed_was_unread {
            (callbacks.on_unread_changed)();
        }
        let empty_reason = if empty_reason == PaneEmptyReason::ClosedLastTab && closed_terminal {
            PaneEmptyReason::ClosedLastTerminal
        } else {
            empty_reason
        };
        // Closing the pane first lets its successor, or the workspace that
        // replaces its own, take the focus from the content before the
        // content hides (see `terminal::unset_focus_within`).
        (callbacks.on_empty)(&pane_outer.clone().upcast(), empty_reason);
        crate::terminal::remove_from_stack_after_repaint(&entry.content);
        return;
    };

    if was_active {
        // Activate the replacement before hiding the outgoing widget: GtkStack
        // maps its first child the instant the visible one is hidden, so
        // detaching after activation keeps that first child from flashing on
        // screen (see `terminal::detach_after_repaint`).
        activate_tab_with_focus(tab_strip, content_stack, tab_state, &new_id, takes_focus);
        clear_tab_unread_if_visible(tab_state, &new_id, &pane_outer.clone().upcast(), callbacks);
    }
    crate::terminal::remove_from_stack_after_repaint(&entry.content);
    if removed_was_unread {
        (callbacks.on_unread_changed)();
    }
    (callbacks.on_state_changed)();
}

// ---------------------------------------------------------------------------
// Browser widget
// ---------------------------------------------------------------------------

#[cfg(any(feature = "webkit", test))]
const DEFAULT_BROWSER_URI: &str = "about:blank";

#[cfg(any(feature = "webkit", test))]
fn is_non_blank_browser_uri(uri: Option<&str>) -> bool {
    uri.is_some_and(|value| !value.is_empty() && value != "about:blank")
}

#[cfg(any(feature = "webkit", test))]
#[derive(Clone, Debug)]
struct BrowserLoadState {
    pending_first_map_uri: Rc<RefCell<Option<String>>>,
    restoring: Rc<Cell<bool>>,
}

#[cfg(any(feature = "webkit", test))]
impl BrowserLoadState {
    fn new(initial_uri: Option<&str>) -> Self {
        let first_map_uri = initial_uri.unwrap_or(DEFAULT_BROWSER_URI).to_string();
        Self {
            pending_first_map_uri: Rc::new(RefCell::new(Some(first_map_uri))),
            restoring: Rc::new(Cell::new(is_non_blank_browser_uri(initial_uri))),
        }
    }

    fn record_explicit_navigation(&self, url: &str, current_webview_uri: Option<&str>) {
        *self.pending_first_map_uri.borrow_mut() = None;
        self.restoring.set(
            is_non_blank_browser_uri(Some(url)) && !is_non_blank_browser_uri(current_webview_uri),
        );
    }

    fn clear_restoring(&self) {
        self.restoring.set(false);
    }

    fn take_first_map_uri(&self) -> Option<String> {
        self.pending_first_map_uri.borrow_mut().take()
    }

    fn accept_notified_uri(&self, uri: &str) -> bool {
        if uri.is_empty() || (self.restoring.get() && !is_non_blank_browser_uri(Some(uri))) {
            return false;
        }
        self.restoring.set(false);
        true
    }
}

#[cfg(feature = "webkit")]
fn step_webview_history(
    webview: &webkit6::WebView,
    url_entry: Option<&gtk::Entry>,
    load_state: &BrowserLoadState,
    saved_uri: &RefCell<Option<String>>,
    callbacks: &RefCell<Rc<PaneCallbacks>>,
    forward: bool,
) {
    let can_step = if forward {
        webview.can_go_forward()
    } else {
        webview.can_go_back()
    };
    if !can_step {
        return;
    }
    let target_item = webview.back_forward_list().and_then(|list| {
        if forward {
            list.forward_item()
        } else {
            list.back_item()
        }
    });
    let target_uri = target_item.map(|item| {
        item.uri()
            .filter(|uri| !uri.is_empty())
            .map(|uri| uri.to_string())
            .unwrap_or_else(|| "about:blank".to_string())
    });
    load_state.clear_restoring();
    if let Some(uri) = target_uri {
        if let Some(entry) = url_entry {
            entry.set_text(&uri);
        }
        *saved_uri.borrow_mut() = Some(uri);
        let callbacks = callbacks.borrow().clone();
        (callbacks.on_state_changed)();
    }
    if forward {
        webview.go_forward();
    } else {
        webview.go_back();
    }
}

#[cfg(feature = "webkit")]
#[derive(Clone)]
struct LiveBrowserHandles {
    webview: webkit6::WebView,
    url_entry: gtk::Entry,
    search_bar: gtk::SearchBar,
    search_entry: gtk::SearchEntry,
    find_controller: webkit6::FindController,
    dom_editable: Rc<Cell<bool>>,
    load_state: BrowserLoadState,
}

#[cfg(feature = "webkit")]
struct PendingBrowserHandles {
    container: gtk::Box,
    initial_uri: Option<String>,
    explicit_uri: Option<String>,
    removed: bool,
    resolved: Option<Box<BrowserHandles>>,
}

#[cfg(feature = "webkit")]
#[derive(Clone)]
enum BrowserHandles {
    Ready(Rc<LiveBrowserHandles>),
    Pending(Rc<RefCell<PendingBrowserHandles>>),
    Unavailable(gtk::Widget),
}

#[cfg(not(feature = "webkit"))]
#[derive(Clone)]
struct BrowserHandles;

impl BrowserShortcutTarget {
    pub fn current_uri(&self) -> Option<String> {
        self.uri.borrow().clone()
    }

    pub fn focus_location(&self) -> bool {
        self.handles.focus_location()
    }

    pub fn go_back(&self) -> bool {
        self.handles.go_back(&self.uri, &self.callbacks)
    }

    pub fn go_forward(&self) -> bool {
        self.handles.go_forward(&self.uri, &self.callbacks)
    }

    pub fn reload(&self) -> bool {
        self.handles.reload()
    }

    pub fn show_inspector(&self) -> bool {
        self.handles.show_inspector()
    }

    pub fn show_console(&self) -> bool {
        self.handles.show_console()
    }

    pub fn show_find(&self) -> bool {
        self.handles.show_find()
    }

    pub fn find_next(&self) -> bool {
        self.handles.find_next()
    }

    pub fn find_previous(&self) -> bool {
        self.handles.find_previous()
    }

    pub fn hide_find(&self) -> bool {
        self.handles.hide_find()
    }

    pub fn use_selection_for_find(&self) -> bool {
        self.handles.use_selection_for_find()
    }

    pub fn is_find_active(&self) -> bool {
        self.handles.is_find_active()
    }

    pub fn is_page_editable(&self) -> bool {
        self.handles.is_page_editable()
    }
}

#[cfg(feature = "webkit")]
impl LiveBrowserHandles {
    fn prepare_for_removal(&self) {
        self.find_controller.search_finish();
        self.search_bar.set_search_mode(false);
        self.dom_editable.set(false);
        self.webview.stop_loading();
    }

    fn navigate(&self, url: &str) {
        let current_uri = self.webview.uri();
        self.load_state
            .record_explicit_navigation(url, current_uri.as_deref());
        self.url_entry.set_text(url);
        self.webview.load_uri(url);
    }

    fn is_find_active(&self) -> bool {
        self.search_bar.is_search_mode()
    }

    fn focus_content(&self) -> bool {
        if self.is_find_active() {
            self.search_entry.grab_focus();
            self.search_entry.select_region(0, -1);
        } else {
            self.webview.grab_focus();
        }
        true
    }

    fn is_page_editable(&self) -> bool {
        self.dom_editable.get()
    }

    fn focus_location(&self) -> bool {
        self.url_entry.grab_focus();
        self.url_entry.select_region(0, -1);
        true
    }

    fn go_back(
        &self,
        saved_uri: &RefCell<Option<String>>,
        callbacks: &RefCell<Rc<PaneCallbacks>>,
    ) -> bool {
        step_webview_history(
            &self.webview,
            Some(&self.url_entry),
            &self.load_state,
            saved_uri,
            callbacks,
            false,
        );
        true
    }

    fn go_forward(
        &self,
        saved_uri: &RefCell<Option<String>>,
        callbacks: &RefCell<Rc<PaneCallbacks>>,
    ) -> bool {
        step_webview_history(
            &self.webview,
            Some(&self.url_entry),
            &self.load_state,
            saved_uri,
            callbacks,
            true,
        );
        true
    }

    fn reload(&self) -> bool {
        self.webview.reload();
        true
    }

    fn show_inspector(&self) -> bool {
        if let Some(inspector) = self.webview.inspector() {
            inspector.show();
            return true;
        }
        false
    }

    fn show_console(&self) -> bool {
        self.show_inspector()
    }

    fn show_find(&self) -> bool {
        self.search_bar.set_search_mode(true);
        self.search_entry.grab_focus();
        self.search_entry.select_region(0, -1);
        if !self.search_entry.text().is_empty() {
            self.search_for_entry_text();
        }
        true
    }

    fn find_next(&self) -> bool {
        if self.is_find_active() {
            self.find_controller.search_next();
            return true;
        }
        false
    }

    fn find_previous(&self) -> bool {
        if self.is_find_active() {
            self.find_controller.search_previous();
            return true;
        }
        false
    }

    fn hide_find(&self) -> bool {
        if !self.is_find_active() {
            return false;
        }
        self.find_controller.search_finish();
        self.search_bar.set_search_mode(false);
        self.webview.grab_focus();
        true
    }

    fn use_selection_for_find(&self) -> bool {
        let search_entry = self.search_entry.downgrade();
        let search_bar = self.search_bar.downgrade();
        let find_controller = self.find_controller.downgrade();
        let webview = self.webview.downgrade();
        self.webview.evaluate_javascript(
            "window.getSelection ? window.getSelection().toString() : '';",
            None,
            None,
            None::<&gtk::gio::Cancellable>,
            move |result| {
                let Ok(value) = result else {
                    return;
                };
                let selection = value.to_str();
                if selection.is_empty() {
                    return;
                }
                let Some(search_bar) = search_bar.upgrade() else {
                    return;
                };
                let Some(search_entry) = search_entry.upgrade() else {
                    return;
                };
                let Some(find_controller) = find_controller.upgrade() else {
                    return;
                };
                let Some(webview) = webview.upgrade() else {
                    return;
                };
                search_bar.set_search_mode(true);
                search_entry.set_text(selection.as_str());
                search_for_browser_text(&find_controller, selection.as_str());
                search_entry.grab_focus();
                search_entry.select_region(0, -1);
                webview.queue_draw();
            },
        );
        true
    }

    fn search_for_entry_text(&self) {
        search_for_browser_text(&self.find_controller, self.search_entry.text().as_str());
    }
}

#[cfg(feature = "webkit")]
impl BrowserHandles {
    fn resolved_from_pending(pending: &Rc<RefCell<PendingBrowserHandles>>) -> Option<Self> {
        pending.borrow().resolved.as_deref().cloned()
    }

    fn prepare_for_removal(&self) {
        match self {
            Self::Ready(handles) => handles.prepare_for_removal(),
            Self::Pending(pending) => {
                let resolved = {
                    let mut slot = pending.borrow_mut();
                    slot.removed = true;
                    slot.resolved.as_deref().cloned()
                };
                if let Some(handles) = resolved {
                    handles.prepare_for_removal();
                }
            }
            Self::Unavailable(_) => {}
        }
    }

    fn navigate(&self, url: &str) {
        match self {
            Self::Ready(handles) => handles.navigate(url),
            Self::Pending(pending) => {
                let resolved = {
                    let mut slot = pending.borrow_mut();
                    if let Some(handles) = slot.resolved.as_deref() {
                        Some(handles.clone())
                    } else {
                        slot.explicit_uri = Some(url.to_string());
                        None
                    }
                };
                if let Some(handles) = resolved {
                    handles.navigate(url);
                }
            }
            Self::Unavailable(_) => {}
        }
    }

    fn focus_content(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.focus_content(),
            Self::Pending(pending) => match Self::resolved_from_pending(pending) {
                Some(handles) => handles.focus_content(),
                None => pending.borrow().container.grab_focus(),
            },
            Self::Unavailable(widget) => widget.grab_focus(),
        }
    }

    fn is_find_active(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.is_find_active(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.is_find_active())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn is_page_editable(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.is_page_editable(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.is_page_editable())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn focus_location(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.focus_location(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.focus_location())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn go_back(
        &self,
        saved_uri: &RefCell<Option<String>>,
        callbacks: &RefCell<Rc<PaneCallbacks>>,
    ) -> bool {
        match self {
            Self::Ready(handles) => handles.go_back(saved_uri, callbacks),
            Self::Pending(pending) => Self::resolved_from_pending(pending)
                .is_some_and(|h| h.go_back(saved_uri, callbacks)),
            Self::Unavailable(_) => false,
        }
    }

    fn go_forward(
        &self,
        saved_uri: &RefCell<Option<String>>,
        callbacks: &RefCell<Rc<PaneCallbacks>>,
    ) -> bool {
        match self {
            Self::Ready(handles) => handles.go_forward(saved_uri, callbacks),
            Self::Pending(pending) => Self::resolved_from_pending(pending)
                .is_some_and(|h| h.go_forward(saved_uri, callbacks)),
            Self::Unavailable(_) => false,
        }
    }

    fn reload(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.reload(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.reload())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn show_inspector(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.show_inspector(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.show_inspector())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn show_console(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.show_console(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.show_console())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn show_find(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.show_find(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.show_find())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn find_next(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.find_next(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.find_next())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn find_previous(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.find_previous(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.find_previous())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn hide_find(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.hide_find(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.hide_find())
            }
            Self::Unavailable(_) => false,
        }
    }

    fn use_selection_for_find(&self) -> bool {
        match self {
            Self::Ready(handles) => handles.use_selection_for_find(),
            Self::Pending(pending) => {
                Self::resolved_from_pending(pending).is_some_and(|h| h.use_selection_for_find())
            }
            Self::Unavailable(_) => false,
        }
    }
}

#[cfg(feature = "webkit")]
fn search_for_browser_text(find_controller: &webkit6::FindController, query: &str) {
    if query.is_empty() {
        find_controller.search_finish();
        return;
    }
    find_controller.search(
        query,
        webkit6::FindOptions::CASE_INSENSITIVE.bits() | webkit6::FindOptions::WRAP_AROUND.bits(),
        u32::MAX,
    );
}

#[cfg(not(feature = "webkit"))]
impl BrowserHandles {
    fn prepare_for_removal(&self) {}

    fn navigate(&self, _url: &str) {}

    fn is_find_active(&self) -> bool {
        false
    }

    fn focus_content(&self) -> bool {
        false
    }

    fn is_page_editable(&self) -> bool {
        false
    }

    fn focus_location(&self) -> bool {
        false
    }

    fn go_back(
        &self,
        _saved_uri: &RefCell<Option<String>>,
        _callbacks: &RefCell<Rc<PaneCallbacks>>,
    ) -> bool {
        false
    }

    fn go_forward(
        &self,
        _saved_uri: &RefCell<Option<String>>,
        _callbacks: &RefCell<Rc<PaneCallbacks>>,
    ) -> bool {
        false
    }

    fn reload(&self) -> bool {
        false
    }

    fn show_inspector(&self) -> bool {
        false
    }

    fn show_console(&self) -> bool {
        false
    }

    fn show_find(&self) -> bool {
        false
    }

    fn find_next(&self) -> bool {
        false
    }

    fn find_previous(&self) -> bool {
        false
    }

    fn hide_find(&self) -> bool {
        false
    }

    fn use_selection_for_find(&self) -> bool {
        false
    }
}

#[cfg(feature = "webkit")]
const LIMUX_BROWSER_EDITABLE_STATE_HANDLER: &str = "limuxEditableState";

#[cfg(feature = "webkit")]
fn env_value_contains_token(value: &str, token: &str) -> bool {
    value
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|part| part.eq_ignore_ascii_case(token))
}

#[cfg(feature = "webkit")]
fn is_kde_wayland_session_from_env<'a>(
    values: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> bool {
    let mut is_wayland = false;
    let mut is_kde = false;

    for (key, value) in values {
        match key {
            "WAYLAND_DISPLAY" if !value.trim().is_empty() => is_wayland = true,
            "XDG_SESSION_TYPE" if value.eq_ignore_ascii_case("wayland") => is_wayland = true,
            "XDG_CURRENT_DESKTOP" | "XDG_SESSION_DESKTOP" | "DESKTOP_SESSION" => {
                is_kde |= env_value_contains_token(value, "kde")
                    || env_value_contains_token(value, "plasma");
            }
            "KDE_FULL_SESSION" if value.eq_ignore_ascii_case("true") || value == "1" => {
                is_kde = true;
            }
            _ => {}
        }
    }

    is_wayland && is_kde
}

#[cfg(feature = "webkit")]
fn is_kde_wayland_session() -> bool {
    let keys = [
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_DESKTOP",
        "DESKTOP_SESSION",
        "KDE_FULL_SESSION",
    ];
    let values = keys
        .into_iter()
        .filter_map(|key| std::env::var(key).ok().map(|value| (key, value)))
        .collect::<Vec<_>>();

    is_kde_wayland_session_from_env(values.iter().map(|(key, value)| (*key, value.as_str())))
}

#[cfg(feature = "webkit")]
fn prepare_private_webkit_dir(base: Option<PathBuf>, leaf: &str) -> Option<String> {
    let root = base?.join("limux");
    std::fs::create_dir_all(&root).ok()?;
    let dir = root.join(leaf);
    limux_control::socket_path::ensure_private_dir(&dir).ok()?;
    dir.to_str().map(str::to_string)
}

#[cfg(feature = "webkit")]
fn shared_browser_network_session() -> webkit6::NetworkSession {
    thread_local! {
        static SESSION: std::cell::OnceCell<webkit6::NetworkSession> =
            const { std::cell::OnceCell::new() };
    }
    SESSION.with(|cell| {
        cell.get_or_init(|| {
            let data_dir = prepare_private_webkit_dir(dirs::data_local_dir(), "webkit-data");
            let cache_dir = prepare_private_webkit_dir(dirs::cache_dir(), "webkit-cache");
            let session = match (data_dir.as_deref(), cache_dir.as_deref()) {
                (Some(data), Some(cache)) => webkit6::NetworkSession::new(Some(data), Some(cache)),
                _ => webkit6::NetworkSession::new_ephemeral(),
            };
            session.set_tls_errors_policy(webkit6::TLSErrorsPolicy::Fail);
            session.set_itp_enabled(true);
            session
        })
        .clone()
    })
}

#[cfg(feature = "webkit")]
fn configure_browser_settings(settings: &webkit6::Settings) {
    settings.set_enable_developer_extras(true);
    settings.set_javascript_can_open_windows_automatically(false);
    settings.set_allow_file_access_from_file_urls(false);
    settings.set_allow_universal_access_from_file_urls(false);
    settings.set_javascript_can_access_clipboard(false);

    if is_kde_wayland_session() {
        settings.set_hardware_acceleration_policy(webkit6::HardwareAccelerationPolicy::Never);
    }
}

#[cfg(feature = "webkit")]
const LIMUX_BROWSER_EDITABLE_STATE_SCRIPT: &str = r#"
(() => {
  const handler = globalThis.webkit?.messageHandlers?.limuxEditableState;
  if (!handler || typeof handler.postMessage !== 'function') {
    return;
  }

  const nonTextInputTypes = new Set([
    'button',
    'checkbox',
    'color',
    'file',
    'hidden',
    'image',
    'radio',
    'range',
    'reset',
    'submit'
  ]);

  const isEditableElement = (element) => {
    if (!element) {
      return false;
    }
    if (element.isContentEditable) {
      return true;
    }

    const tagName = (element.tagName || '').toUpperCase();
    if (tagName === 'TEXTAREA') {
      return !element.readOnly && !element.disabled;
    }
    if (tagName === 'SELECT') {
      return !element.disabled;
    }
    if (tagName !== 'INPUT') {
      return false;
    }

    const type = (element.type || '').toLowerCase();
    return !nonTextInputTypes.has(type) && !element.readOnly && !element.disabled;
  };

  const publish = () => {
    handler.postMessage(Boolean(isEditableElement(document.activeElement)));
  };

  publish();
  document.addEventListener('focusin', publish, true);
  document.addEventListener('focusout', () => queueMicrotask(publish), true);
  window.addEventListener('pageshow', publish, true);
})();
"#;

#[cfg(feature = "webkit")]
fn pending_browser_widget(initial_uri: Option<&str>) -> (gtk::Widget, String, BrowserHandles) {
    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(true)
        .vexpand(true)
        .focusable(true)
        .build();
    let inner = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .vexpand(true)
        .spacing(12)
        .build();
    let spinner = gtk::Spinner::new();
    spinner.start();
    let label = gtk::Label::new(Some("Checking browser sandbox..."));
    label.add_css_class("dim-label");
    inner.append(&spinner);
    inner.append(&label);
    container.append(&inner);

    let pending = Rc::new(RefCell::new(PendingBrowserHandles {
        container: container.clone(),
        initial_uri: initial_uri.map(str::to_string),
        explicit_uri: None,
        removed: false,
        resolved: None,
    }));
    (
        container.upcast(),
        "Browser".to_string(),
        BrowserHandles::Pending(pending),
    )
}

#[cfg(feature = "webkit")]
fn register_pending_browser_upgrade(
    tab_id: &str,
    initial_owner: std::rc::Weak<PaneInternals>,
    pending: Rc<RefCell<PendingBrowserHandles>>,
    saved_uri: Rc<RefCell<Option<String>>>,
    callbacks: Rc<RefCell<Rc<PaneCallbacks>>>,
) {
    let tab_id = tab_id.to_string();
    crate::browser_sandbox::register_main_thread_waiter(move |availability| {
        let (container, initial_uri, explicit_uri) = {
            let slot = pending.borrow();
            if slot.removed || slot.resolved.is_some() {
                return;
            }
            (
                slot.container.clone(),
                slot.initial_uri.clone(),
                slot.explicit_uri.clone(),
            )
        };

        let Some(owner) = terminal_tab_owner(&tab_id).or_else(|| initial_owner.upgrade()) else {
            return;
        };

        let had_focus = crate::terminal::focus_is_within(container.upcast_ref());
        while let Some(child) = container.first_child() {
            container.remove(&child);
        }
        container.set_focusable(false);

        let (child_widget, resolved_handles) = match availability {
            Ok(_) => {
                let effective_uri = explicit_uri.as_deref().or(initial_uri.as_deref());
                let (widget, _, handles) =
                    build_live_browser_widget(effective_uri, saved_uri.clone(), callbacks.clone());
                if let Some(uri) = explicit_uri.as_deref() {
                    handles.navigate(uri);
                }
                if is_tab_dragging() {
                    set_browser_widget_targeting_enabled(&widget, false);
                }
                container.append(&widget);
                (widget, handles)
            }
            Err(error) => {
                let (widget, _, handles) = unavailable_browser_widget(error);
                container.append(&widget);
                (widget, handles)
            }
        };
        let _ = child_widget;

        pending.borrow_mut().resolved = Some(Box::new(resolved_handles.clone()));
        {
            let mut tabs = owner.tab_state.borrow_mut();
            if let Some(entry) = tabs.find_tab_mut(&tab_id) {
                if let TabKind::Browser { state } = &mut entry.kind {
                    state.handles = resolved_handles.clone();
                }
            }
        }
        if had_focus {
            resolved_handles.focus_content();
        }
    });
}

#[cfg(feature = "webkit")]
fn create_browser_widget(
    initial_uri: Option<&str>,
    saved_uri: Rc<RefCell<Option<String>>>,
    callbacks: Rc<RefCell<Rc<PaneCallbacks>>>,
) -> (gtk::Widget, String, BrowserHandles) {
    match crate::browser_sandbox::status_nonblocking_or_start() {
        crate::browser_sandbox::ProbeState::Pending => pending_browser_widget(initial_uri),
        crate::browser_sandbox::ProbeState::Ready(Err(error)) => unavailable_browser_widget(&error),
        crate::browser_sandbox::ProbeState::Ready(Ok(_)) => {
            build_live_browser_widget(initial_uri, saved_uri, callbacks)
        }
    }
}

#[cfg(feature = "webkit")]
fn build_live_browser_widget(
    initial_uri: Option<&str>,
    saved_uri: Rc<RefCell<Option<String>>>,
    callbacks: Rc<RefCell<Rc<PaneCallbacks>>>,
) -> (gtk::Widget, String, BrowserHandles) {
    use webkit6::prelude::*;

    let user_content_manager = webkit6::UserContentManager::new();
    let dom_editable = Rc::new(Cell::new(false));
    let _ = user_content_manager
        .register_script_message_handler(LIMUX_BROWSER_EDITABLE_STATE_HANDLER, None);
    user_content_manager.add_script(&webkit6::UserScript::new(
        LIMUX_BROWSER_EDITABLE_STATE_SCRIPT,
        webkit6::UserContentInjectedFrames::AllFrames,
        webkit6::UserScriptInjectionTime::Start,
        &[],
        &[],
    ));
    {
        let dom_editable = dom_editable.clone();
        user_content_manager.connect_script_message_received(
            Some(LIMUX_BROWSER_EDITABLE_STATE_HANDLER),
            move |_, value| {
                dom_editable.set(if value.is_boolean() {
                    value.to_boolean()
                } else {
                    value.to_str().as_str() == "true"
                });
            },
        );
    }

    let browser_network_session = shared_browser_network_session();
    let webview = webkit6::WebView::builder()
        .network_session(&browser_network_session)
        .user_content_manager(&user_content_manager)
        .hexpand(true)
        .vexpand(true)
        .build();
    webview.add_css_class(BROWSER_WEB_VIEW_CSS_CLASS);
    webview.set_halign(gtk::Align::Fill);
    webview.set_valign(gtk::Align::Fill);
    webview.set_overflow(gtk::Overflow::Hidden);

    if let Some(settings) = webkit6::prelude::WebViewExt::settings(&webview) {
        configure_browser_settings(&settings);
    }

    let url_entry = gtk::Entry::builder()
        .placeholder_text("Enter URL...")
        .hexpand(true)
        .build();
    for css_class in BROWSER_URL_ENTRY_CSS_CLASSES {
        url_entry.add_css_class(css_class);
    }

    let back_btn = icon_button("go-previous-symbolic", "Back");
    let fwd_btn = icon_button("go-next-symbolic", "Forward");
    let reload_btn = icon_button("view-refresh-symbolic", "Reload");

    let nav_bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    nav_bar.add_css_class("limux-pane-header");
    nav_bar.append(&back_btn);
    nav_bar.append(&fwd_btn);
    nav_bar.append(&reload_btn);
    nav_bar.append(&url_entry);

    let load_state = BrowserLoadState::new(initial_uri);
    {
        let webview = webview.downgrade();
        let url_entry = url_entry.downgrade();
        let saved_uri = saved_uri.clone();
        let callbacks = callbacks.clone();
        let load_state = load_state.clone();
        back_btn.connect_clicked(move |_| {
            if let Some(webview) = webview.upgrade() {
                let entry = url_entry.upgrade();
                step_webview_history(
                    &webview,
                    entry.as_ref(),
                    &load_state,
                    &saved_uri,
                    &callbacks,
                    false,
                );
            }
        });
    }
    {
        let webview = webview.downgrade();
        let url_entry = url_entry.downgrade();
        let saved_uri = saved_uri.clone();
        let callbacks = callbacks.clone();
        let load_state = load_state.clone();
        fwd_btn.connect_clicked(move |_| {
            if let Some(webview) = webview.upgrade() {
                let entry = url_entry.upgrade();
                step_webview_history(
                    &webview,
                    entry.as_ref(),
                    &load_state,
                    &saved_uri,
                    &callbacks,
                    true,
                );
            }
        });
    }
    {
        let webview = webview.downgrade();
        reload_btn.connect_clicked(move |_| {
            if let Some(webview) = webview.upgrade() {
                webview.reload();
            }
        });
    }
    {
        let webview = webview.downgrade();
        let saved_uri = saved_uri.clone();
        let callbacks = callbacks.clone();
        let load_state = load_state.clone();
        url_entry.connect_activate(move |entry| {
            if let Some(webview) = webview.upgrade() {
                let url = normalize_browser_entry_input(&entry.text());
                let current_uri = webview.uri();
                load_state.record_explicit_navigation(&url, current_uri.as_deref());
                entry.set_text(&url);
                *saved_uri.borrow_mut() = Some(url.clone());
                let callbacks = callbacks.borrow().clone();
                (callbacks.on_state_changed)();
                webview.load_uri(&url);
            }
        });
    }
    {
        let load_state = load_state.clone();
        webview.connect_load_failed(move |_, _, _, _| {
            load_state.clear_restoring();
            false
        });
    }
    {
        let entry = url_entry.downgrade();
        let saved_uri = saved_uri.clone();
        let callbacks = callbacks.clone();
        let load_state = load_state.clone();
        webview.connect_uri_notify(move |wv| {
            if let Some(uri) = wv.uri() {
                let uri_str: String = uri.into();
                if !load_state.accept_notified_uri(&uri_str) {
                    return;
                }
                if let Some(entry) = entry.upgrade() {
                    entry.set_text(&uri_str);
                }
                *saved_uri.borrow_mut() = Some(uri_str);
                let callbacks = callbacks.borrow().clone();
                (callbacks.on_state_changed)();
            }
        });
    }

    let find_controller = webview
        .find_controller()
        .expect("webkit webview should expose a find controller");
    let search_entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .placeholder_text("Find in page")
        .build();
    for css_class in BROWSER_SEARCH_ENTRY_CSS_CLASSES {
        search_entry.add_css_class(css_class);
    }
    let search_bar = gtk::SearchBar::new();
    search_bar.set_show_close_button(true);
    search_bar.connect_entry(&search_entry);
    search_bar.set_child(Some(&search_entry));
    {
        let search_bar = search_bar.downgrade();
        let find_controller = find_controller.downgrade();
        let webview = webview.downgrade();
        search_entry.connect_stop_search(move |_| {
            if let Some(find_controller) = find_controller.upgrade() {
                find_controller.search_finish();
            }
            if let Some(search_bar) = search_bar.upgrade() {
                search_bar.set_search_mode(false);
            }
            if let Some(webview) = webview.upgrade() {
                webview.grab_focus();
            }
        });
    }
    {
        let dom_editable = dom_editable.clone();
        webview.connect_load_changed(move |_, _| {
            dom_editable.set(false);
        });
    }

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    vbox.append(&nav_bar);
    vbox.append(&search_bar);
    vbox.append(&webview.clone());
    vbox.set_hexpand(true);
    vbox.set_vexpand(true);
    vbox.set_halign(gtk::Align::Fill);
    vbox.set_valign(gtk::Align::Fill);
    vbox.set_overflow(gtk::Overflow::Hidden);
    vbox.add_css_class("limux-browser");

    let browser_handles = BrowserHandles::Ready(Rc::new(LiveBrowserHandles {
        webview: webview.clone(),
        url_entry: url_entry.clone(),
        search_bar: search_bar.clone(),
        search_entry: search_entry.clone(),
        find_controller: find_controller.clone(),
        dom_editable,
        load_state: load_state.clone(),
    }));

    {
        let find_controller = find_controller.downgrade();
        search_entry.connect_search_changed(move |entry| {
            if let Some(find_controller) = find_controller.upgrade() {
                search_for_browser_text(&find_controller, entry.text().as_str());
            }
        });
    }

    // Load default URL only on the first map unless explicit navigation already
    // chose a target. The WebView preserves its page and history across
    // reparenting (splits), so subsequent maps must not reload.
    {
        let webview = webview.downgrade();
        vbox.connect_map(move |_| {
            if let Some(uri) = load_state.take_first_map_uri() {
                if let Some(webview) = webview.upgrade() {
                    webview.load_uri(&uri);
                }
            }
        });
    }

    (vbox.upcast(), "Browser".to_string(), browser_handles)
}

#[cfg(feature = "webkit")]
fn unavailable_browser_widget(error: &str) -> (gtk::Widget, String, BrowserHandles) {
    let placeholder = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(true)
        .vexpand(true)
        .focusable(true)
        .build();
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .spacing(12)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .build();
    let title = gtk::Label::builder()
        .label("Browser unavailable")
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    title.add_css_class("title-3");
    let guidance = gtk::Label::builder()
        .label("WebKit could not start its sandbox. Check this installation's user-namespace policy and sandbox helpers, then restart Limux.")
        .wrap(true)
        .justify(gtk::Justification::Center)
        .max_width_chars(75)
        .build();
    let explanation = gtk::Label::builder()
        .label(error)
        .wrap(true)
        // A path has no spaces to break at.
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .selectable(true)
        .max_width_chars(75)
        .margin_top(6)
        .build();
    let details = gtk::Expander::new(Some("Technical details"));
    details.set_halign(gtk::Align::Center);
    details.set_child(Some(&explanation));
    let saved = gtk::Label::builder()
        .label("Your browser tab is saved. Terminals remain available.")
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    content.append(&title);
    content.append(&guidance);
    content.append(&saved);
    content.append(&details);
    // The details can be taller than the pane.
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .vexpand(true)
        .child(&content)
        .build();
    placeholder.append(&scroller);
    let widget = placeholder.upcast::<gtk::Widget>();
    (
        widget.clone(),
        "Browser".to_string(),
        BrowserHandles::Unavailable(widget),
    )
}

#[cfg(any(feature = "webkit", test))]
fn normalize_browser_entry_input(input: &str) -> String {
    let input = input.trim();
    if link_uri::is_typed_browser_url(input) {
        return input.to_string();
    }
    if let Some(scheme) = browser_entry_host_scheme(input) {
        return format!("{scheme}://{input}");
    }
    let query = glib::Uri::escape_string(input, Some(" "), false).replace(' ', "+");
    format!("https://www.google.com/search?q={query}")
}

/// The scheme to open address-bar input with, or `None` when it names no host
/// and is a search.
#[cfg(any(feature = "webkit", test))]
fn browser_entry_host_scheme(input: &str) -> Option<&'static str> {
    if input.contains(char::is_whitespace) {
        return None;
    }
    let uri = glib::Uri::parse(&format!("http://{input}"), glib::UriFlags::PARSE_RELAXED).ok()?;
    if uri.userinfo().is_some() {
        return None;
    }
    let host = uri.host().filter(|host| !host.is_empty())?;
    let has_valid_dotted_host = host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.contains("..");
    // As in other browsers, only public names default to https. One word
    // without a port stays a search.
    let single_label_with_port = uri.port() != -1
        && !host.contains('.')
        && host.starts_with(|ch: char| ch.is_ascii_alphabetic());
    let is_localhost = host.eq_ignore_ascii_case("localhost")
        || (has_valid_dotted_host && host.to_ascii_lowercase().ends_with(".localhost"));
    if is_localhost || host.parse::<std::net::IpAddr>().is_ok() || single_label_with_port {
        return Some("http");
    }
    has_valid_dotted_host.then_some("https")
}

#[cfg(not(feature = "webkit"))]
fn create_browser_widget(
    initial_uri: Option<&str>,
    saved_uri: Rc<RefCell<Option<String>>>,
    _callbacks: Rc<RefCell<Rc<PaneCallbacks>>>,
) -> (gtk::Widget, String, BrowserHandles) {
    *saved_uri.borrow_mut() = initial_uri.map(|value| value.to_string());
    let placeholder = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .spacing(12)
        .build();

    let msg = gtk::Label::builder()
        .label("Browser requires webkit6")
        .build();
    msg.set_css_classes(&["dim-label"]);

    let hint = gtk::Label::builder()
        .label("sudo apt install libwebkitgtk-6.0-dev\ncargo build --features webkit")
        .justify(gtk::Justification::Center)
        .build();
    hint.set_css_classes(&["dim-label"]);

    placeholder.append(&msg);
    placeholder.append(&hint);
    placeholder.set_hexpand(true);
    placeholder.set_vexpand(true);

    let handles = BrowserHandles;

    (placeholder.upcast(), "Browser".to_string(), handles)
}

#[cfg(test)]
mod tests {
    use super::{
        classify_content_drop_zone, content_drop_preview_rect, display_terminal_title,
        effective_drop_target_dimensions, is_usable_autostart_runtime_dir,
        next_active_after_tab_removal, normalize_browser_entry_input,
        normalize_reorder_insert_index, pane_action_tooltip, resolve_surface_hint,
        resolved_link_destination, select_terminal_commands, select_terminal_tab,
        surface_hint_match, workspace_autostart_initial_input, workspace_autostart_script,
        ContentDropZone, HintResolution, SurfaceHintMatch, TabDragPayload,
        BROWSER_SEARCH_ENTRY_CSS_CLASS, BROWSER_SEARCH_ENTRY_CSS_CLASSES,
        BROWSER_URL_ENTRY_CSS_CLASS, BROWSER_URL_ENTRY_CSS_CLASSES, HOST_ENTRY_CSS_CLASS, PANE_CSS,
        TAB_RENAME_ENTRY_CSS_CLASS, TAB_RENAME_ENTRY_CSS_CLASSES,
    };
    #[cfg(feature = "webkit")]
    use super::{
        env_value_contains_token, is_kde_wayland_session_from_env, BROWSER_WEB_VIEW_CSS_CLASS,
    };
    use crate::shortcut_config::{default_shortcuts, resolve_shortcuts_from_str, ShortcutId};
    use crate::{app_config::LinkOpenDestination, terminal::LinkOpenRequest};

    #[test]
    fn explicit_terminal_target_can_follow_the_active_tab() {
        // `5:agent` is the surface id a moved tab's shell keeps.
        for target in ["agent", "4:agent", "surface:4:agent", "5:agent"] {
            assert_eq!(
                select_terminal_tab(4, ["shell", "agent"], Some("shell"), Some(target)),
                Some("agent"),
            );
        }
    }

    #[test]
    fn explicit_missing_terminal_does_not_fall_back_to_active_tab() {
        for target in [
            "missing",
            "5:missing",
            "",
            "   ",
            "surface:",
            " surface:   ",
        ] {
            assert_eq!(
                select_terminal_tab(4, ["shell", "agent"], Some("shell"), Some(target)),
                None,
            );
        }
    }

    #[test]
    fn implicit_terminal_target_prefers_active_terminal_then_first_terminal() {
        assert_eq!(
            select_terminal_tab(4, ["shell", "agent"], Some("agent"), None),
            Some("agent"),
        );
        assert_eq!(
            select_terminal_tab(4, ["shell", "agent"], Some("browser"), None),
            Some("shell"),
        );
        assert_eq!(select_terminal_tab(4, [], None, None), None);
    }

    #[test]
    fn explicit_terminal_command_can_suppress_workspace_autostart() {
        assert_eq!(
            select_terminal_commands(None, Some("ssh user@server".to_string()), true),
            (None, None)
        );
        assert_eq!(
            select_terminal_commands(None, Some("ssh user@server".to_string()), false),
            (None, Some("ssh user@server".to_string()))
        );
        assert_eq!(
            select_terminal_commands(
                Some("codex resume abc".to_string()),
                Some("ssh user@server".to_string()),
                true,
            ),
            (Some("codex resume abc".to_string()), None)
        );
    }

    #[test]
    fn workspace_autostart_uses_hidden_initial_input() {
        use crate::ghostty_config::AutostartShellKind;

        let posix_path = std::path::Path::new("/run/user/1000/limux/workspace-autostart-42-0.sh");
        assert_eq!(
            workspace_autostart_initial_input(posix_path, AutostartShellKind::Posix).as_deref(),
            Some(". /run/user/1000/limux/workspace-autostart-42-0.sh\n")
        );
        assert_eq!(
            workspace_autostart_script("echo ready", posix_path, AutostartShellKind::Posix)
                .as_deref(),
            Some(
                "#!/bin/sh\nrm -f -- /run/user/1000/limux/workspace-autostart-42-0.sh\necho ready\n"
            )
        );

        let fish_path =
            std::path::Path::new("/run/user/1000/limux dir/workspace-autostart-42-1.fish");
        assert_eq!(
            workspace_autostart_initial_input(fish_path, AutostartShellKind::Fish).as_deref(),
            Some("source '/run/user/1000/limux dir/workspace-autostart-42-1.fish'\n")
        );
        assert_eq!(
            workspace_autostart_script("echo ready", fish_path, AutostartShellKind::Fish)
                .as_deref(),
            Some(
                "#!/usr/bin/env fish\ncommand rm -f -- '/run/user/1000/limux dir/workspace-autostart-42-1.fish'\necho ready\n"
            )
        );

        let nu_path = std::path::Path::new("/run/user/1000/limux dir/workspace-autostart-42-2.nu");
        assert_eq!(
            workspace_autostart_initial_input(nu_path, AutostartShellKind::Nushell).as_deref(),
            Some("source \"/run/user/1000/limux dir/workspace-autostart-42-2.nu\"\n")
        );
        assert_eq!(
            workspace_autostart_script("print ready", nu_path, AutostartShellKind::Nushell)
                .as_deref(),
            Some(
                "^rm -f -- \"/run/user/1000/limux dir/workspace-autostart-42-2.nu\"\nprint ready\n"
            )
        );
    }

    #[test]
    fn flatpak_autostart_refuses_tmp_fallback_outside_xdg_runtime_dir() {
        use std::ffi::OsStr;
        use std::path::Path;

        assert!(is_usable_autostart_runtime_dir(
            Path::new("/tmp/limux-1000"),
            None,
            None,
        ));
        assert!(is_usable_autostart_runtime_dir(
            Path::new("/run/user/1000/limux"),
            Some(OsStr::new(crate::APP_ID)),
            Some(OsStr::new("/run/user/1000")),
        ));
        assert!(!is_usable_autostart_runtime_dir(
            Path::new("/tmp/limux-1000"),
            Some(OsStr::new(crate::APP_ID)),
            Some(OsStr::new("/run/user/1000")),
        ));
        assert!(!is_usable_autostart_runtime_dir(
            Path::new("/tmp/limux-1000"),
            Some(OsStr::new(crate::APP_ID)),
            None,
        ));
        assert!(!is_usable_autostart_runtime_dir(
            Path::new("/run/user/1000/limux-1000"),
            Some(OsStr::new(crate::APP_ID)),
            Some(OsStr::new("/run/user/1000")),
        ));
        assert!(!is_usable_autostart_runtime_dir(
            Path::new("relative/limux"),
            Some(OsStr::new(crate::APP_ID)),
            Some(OsStr::new("relative")),
        ));
    }

    #[test]
    fn terminal_title_truncation_preserves_utf8_boundaries() {
        let short_unicode = "12345678901234567890🚀x";
        let long_unicode = "12345678901234567890🚀xyz";

        assert_eq!(display_terminal_title(short_unicode), short_unicode);
        assert_eq!(
            display_terminal_title(long_unicode),
            "12345678901234567890🚀…"
        );
        assert_eq!(
            display_terminal_title("12345678901234567890123"),
            "123456789012345678901…"
        );
    }

    #[test]
    fn pane_action_tooltip_reflects_remaps_and_unbinds() {
        let defaults = default_shortcuts();
        assert_eq!(
            pane_action_tooltip(&defaults, "New terminal tab", Some(ShortcutId::NewTerminal)),
            "New terminal tab (Ctrl+Alt+T)"
        );
        assert_eq!(
            pane_action_tooltip(&defaults, "New browser tab", None),
            "New browser tab"
        );

        let remapped = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "split_right": "<Ctrl><Alt>d"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            pane_action_tooltip(&remapped, "Split right", Some(ShortcutId::SplitRight)),
            "Split right (Ctrl+Alt+D)"
        );

        let unbound = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "close_focused_pane": null
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            pane_action_tooltip(&unbound, "Close pane", Some(ShortcutId::CloseFocusedPane)),
            "Close pane"
        );
    }

    #[test]
    fn pane_css_keeps_entry_layout_classes_separate_from_shared_theme() {
        assert!(PANE_CSS.contains(".limux-tab-rename-entry"));
        assert!(PANE_CSS.contains(".limux-browser-url-entry"));
        assert!(PANE_CSS.contains(".limux-browser-search-entry"));
        #[cfg(feature = "webkit")]
        assert!(PANE_CSS.contains(BROWSER_WEB_VIEW_CSS_CLASS));
        assert!(!PANE_CSS.contains("border: 1px solid rgba(0, 145, 255, 0.5);"));
    }

    #[test]
    fn pane_entries_use_shared_host_entry_class() {
        assert_eq!(
            TAB_RENAME_ENTRY_CSS_CLASSES,
            [HOST_ENTRY_CSS_CLASS, TAB_RENAME_ENTRY_CSS_CLASS]
        );
        assert_eq!(
            BROWSER_URL_ENTRY_CSS_CLASSES,
            [HOST_ENTRY_CSS_CLASS, BROWSER_URL_ENTRY_CSS_CLASS]
        );
        assert_eq!(
            BROWSER_SEARCH_ENTRY_CSS_CLASSES,
            [HOST_ENTRY_CSS_CLASS, BROWSER_SEARCH_ENTRY_CSS_CLASS]
        );
    }

    #[cfg(feature = "webkit")]
    #[test]
    fn browser_environment_token_matching_requires_real_tokens() {
        assert!(env_value_contains_token("KDE", "kde"));
        assert!(env_value_contains_token("GNOME:KDE", "kde"));
        assert!(env_value_contains_token("plasma-wayland", "plasma"));
        assert!(!env_value_contains_token("notkde", "kde"));
        assert!(!env_value_contains_token("kdevelopment", "kde"));
    }

    #[cfg(feature = "webkit")]
    #[test]
    fn kde_wayland_detection_matches_reported_browser_corruption_environment() {
        assert!(is_kde_wayland_session_from_env([
            ("XDG_CURRENT_DESKTOP", "KDE"),
            ("XDG_SESSION_TYPE", "wayland"),
        ]));
        assert!(is_kde_wayland_session_from_env([
            ("DESKTOP_SESSION", "plasma"),
            ("WAYLAND_DISPLAY", "wayland-0"),
        ]));
        assert!(!is_kde_wayland_session_from_env([
            ("XDG_CURRENT_DESKTOP", "KDE"),
            ("XDG_SESSION_TYPE", "x11"),
        ]));
        assert!(!is_kde_wayland_session_from_env([
            ("XDG_CURRENT_DESKTOP", "GNOME"),
            ("WAYLAND_DISPLAY", "wayland-0"),
        ]));
    }

    #[test]
    fn surface_hint_matches_its_tab_from_any_pane() {
        use SurfaceHintMatch::{StalePane, SurfaceId, TabId};
        let m = |hint| surface_hint_match(42, "tab-a", hint);
        assert_eq!(m("surface:42:tab-a"), Some(SurfaceId));
        assert_eq!(m("tab-a"), Some(TabId));
        // A shell keeps the surface id it started with after its tab moves.
        assert_eq!(m("7:tab-a"), Some(StalePane));
        assert_eq!(m("surface:7:tab-a"), Some(StalePane));
        for hint in ["42:tab-b", "pane:tab-a", "+7:tab-a", "", "surface:"] {
            assert_eq!(m(hint), None, "{hint}");
        }
    }

    #[test]
    fn surface_hint_matches_a_restored_tab_id_with_a_colon() {
        use SurfaceHintMatch::{StalePane, SurfaceId, TabId};
        // Restored tab ids are kept as saved, whatever they contain.
        assert_eq!(surface_hint_match(20, "0:main", "0:main"), Some(TabId));
        assert_eq!(
            surface_hint_match(20, "0:main", "20:0:main"),
            Some(SurfaceId)
        );
        assert_eq!(
            surface_hint_match(20, "0:main", "5:0:main"),
            Some(StalePane)
        );
        assert_eq!(
            surface_hint_match(20, "0:main", "surface:5:0:main"),
            Some(StalePane)
        );
        assert_eq!(surface_hint_match(20, "0:main", "main"), None);
        assert_eq!(surface_hint_match(20, "1:x", "2:x"), None);
        // `0:main` also names the tab `main` through a stale pane 0.
        assert_eq!(surface_hint_match(10, "main", "0:main"), Some(StalePane));
    }

    #[test]
    fn an_exact_tab_id_wins_over_a_stale_pane_alias() {
        // `main` in pane 10, `0:main` in pane 20.
        let tabs = [(10, "main"), (20, "0:main")];
        let resolve = |hint| {
            resolve_surface_hint(tabs.iter().filter_map(|&(pane_id, tab_id)| {
                surface_hint_match(pane_id, tab_id, hint).map(|rank| (rank, pane_id))
            }))
        };
        assert_eq!(resolve("0:main"), HintResolution::Unique(20));
        assert_eq!(resolve("10:main"), HintResolution::Unique(10));
        assert_eq!(resolve("20:0:main"), HintResolution::Unique(20));
        assert_eq!(resolve("main"), HintResolution::Unique(10));
        // Two stale aliases, nothing exact.
        assert_eq!(
            resolve_surface_hint([
                (SurfaceHintMatch::StalePane, 1),
                (SurfaceHintMatch::StalePane, 2),
            ]),
            HintResolution::Ambiguous
        );
        assert_eq!(
            resolve_surface_hint::<SurfaceHintMatch, u32>([]),
            HintResolution::NotFound
        );
    }

    #[test]
    fn an_empty_hint_or_tab_id_matches_nothing() {
        for hint in ["", "  ", "surface:", "7:", "surface:7:"] {
            assert_eq!(surface_hint_match(7, "", hint), None, "{hint:?}");
        }
    }

    #[test]
    fn a_tab_id_wins_over_another_tab_s_surface_id() {
        // `main` in pane 10 has the surface id `10:main`, a restored tab's id.
        let tabs = [(10, "main"), (20, "10:main")];
        let resolve = |hint| {
            resolve_surface_hint(tabs.iter().filter_map(|&(pane_id, tab_id)| {
                surface_hint_match(pane_id, tab_id, hint).map(|rank| (rank, pane_id))
            }))
        };
        assert_eq!(resolve("10:main"), HintResolution::Unique(20));
        assert_eq!(resolve("main"), HintResolution::Unique(10));
        assert_eq!(resolve("20:10:main"), HintResolution::Unique(20));
    }

    #[test]
    fn explicit_terminal_target_prefers_the_exact_tab_in_a_pane() {
        assert_eq!(
            select_terminal_tab(20, ["main", "0:main"], Some("main"), Some("0:main")),
            Some("0:main"),
        );
    }

    #[test]
    fn tab_drag_payload_round_trips() {
        let payload = TabDragPayload::new(17, "tab-123");
        let encoded = payload.encode();
        assert_eq!(encoded, "17:tab-123");
        assert_eq!(TabDragPayload::decode(&encoded), Some(payload));
    }

    #[test]
    fn tab_drag_payload_rejects_invalid_values() {
        assert_eq!(TabDragPayload::decode(""), None);
        assert_eq!(TabDragPayload::decode("17"), None);
        assert_eq!(TabDragPayload::decode("abc:tab"), None);
        assert_eq!(TabDragPayload::decode("17:"), None);
    }

    #[test]
    fn normalize_reorder_insert_index_adjusts_forward_moves() {
        assert_eq!(normalize_reorder_insert_index(1, 4), Some(3));
        assert_eq!(normalize_reorder_insert_index(4, 1), Some(1));
        assert_eq!(normalize_reorder_insert_index(2, 2), None);
        assert_eq!(normalize_reorder_insert_index(2, 3), None);
    }

    #[test]
    fn next_active_after_tab_removal_prefers_neighbor_when_active_removed() {
        assert_eq!(
            next_active_after_tab_removal(&["a", "b", "c"], Some("b"), 1),
            Some("c".to_string())
        );
        assert_eq!(
            next_active_after_tab_removal(&["a", "b", "c"], Some("a"), 0),
            Some("b".to_string())
        );
        assert_eq!(
            next_active_after_tab_removal(&["a", "b", "c"], Some("a"), 2),
            Some("a".to_string())
        );
        assert_eq!(
            next_active_after_tab_removal(&["only"], Some("only"), 0),
            None
        );
    }

    #[test]
    fn classify_content_drop_zone_prefers_edges_before_center() {
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 10.0, 40.0),
            Some(ContentDropZone::Left)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 90.0, 40.0),
            Some(ContentDropZone::Right)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 50.0, 5.0),
            Some(ContentDropZone::Top)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 50.0, 75.0),
            Some(ContentDropZone::Bottom)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 50.0, 40.0),
            Some(ContentDropZone::Center)
        );
        assert_eq!(classify_content_drop_zone(0.0, 80.0, 50.0, 40.0), None);
    }

    #[test]
    fn classify_content_drop_zone_uses_quarter_bands_not_thirds() {
        assert_eq!(
            classify_content_drop_zone(100.0, 100.0, 24.0, 50.0),
            Some(ContentDropZone::Left)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 100.0, 26.0, 50.0),
            Some(ContentDropZone::Center)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 100.0, 50.0, 24.0),
            Some(ContentDropZone::Top)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 100.0, 50.0, 26.0),
            Some(ContentDropZone::Center)
        );
    }

    #[test]
    fn content_drop_preview_rect_uses_even_halves() {
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Left),
            (0.0, 0.0, 0.5, 1.0)
        );
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Right),
            (0.5, 0.0, 0.5, 1.0)
        );
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Top),
            (0.0, 0.0, 1.0, 0.5)
        );
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Bottom),
            (0.0, 0.5, 1.0, 0.5)
        );
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Center),
            (0.25, 0.25, 0.5, 0.5)
        );
    }

    #[test]
    fn effective_drop_target_dimensions_fall_back_to_content_area() {
        assert_eq!(
            effective_drop_target_dimensions(0, 0, 320, 180),
            Some((320.0, 180.0))
        );
        assert_eq!(
            effective_drop_target_dimensions(120, 60, 320, 180),
            Some((320.0, 180.0))
        );
        assert_eq!(effective_drop_target_dimensions(0, 0, 0, 180), None);
    }

    #[test]
    fn normalize_browser_entry_input_preserves_search_and_domain_behavior() {
        let cases = [
            ("https://example.com", "https://example.com"),
            ("localhost", "http://localhost"),
            ("localhost:3000", "http://localhost:3000"),
            ("localhost/path", "http://localhost/path"),
            ("localhost?q=1", "http://localhost?q=1"),
            ("LOCALHOST:3000", "http://LOCALHOST:3000"),
            ("sub.localhost:3000", "http://sub.localhost:3000"),
            ("SUB.LOCALHOST:3000", "http://SUB.LOCALHOST:3000"),
            ("localhost.run", "https://localhost.run"),
            ("localhost.example.com", "https://localhost.example.com"),
            (
                "localhost docs",
                "https://www.google.com/search?q=localhost+docs",
            ),
            ("example.com", "https://example.com"),
            (
                "example search",
                "https://www.google.com/search?q=example+search",
            ),
            // Plain hosts and addresses, where development servers run.
            ("127.0.0.1:3000", "http://127.0.0.1:3000"),
            ("192.168.1.10:8000/x", "http://192.168.1.10:8000/x"),
            ("[::1]:3000", "http://[::1]:3000"),
            ("devbox:3000/path", "http://devbox:3000/path"),
            ("example.com:8443", "https://example.com:8443"),
            (
                "example.com/?to=http://a.test",
                "https://example.com/?to=http://a.test",
            ),
            // A scheme the user typed stays.
            ("HTTPS://example.com", "HTTPS://example.com"),
            (" https://example.com ", "https://example.com"),
            ("file:///home/me/index.html", "file:///home/me/index.html"),
            (
                "file:///home/me/my file.html",
                "file:///home/me/my file.html",
            ),
            ("about:blank", "about:blank"),
            // Searches keep every character.
            (
                "node.js tutorial",
                "https://www.google.com/search?q=node.js+tutorial",
            ),
            (
                "C# & C++ 100%",
                "https://www.google.com/search?q=C%23+%26+C%2B%2B+100%25",
            ),
            ("caf\u{e9}", "https://www.google.com/search?q=caf%C3%A9"),
            ("devbox", "https://www.google.com/search?q=devbox"),
            ("std::vec", "https://www.google.com/search?q=std%3A%3Avec"),
            (
                "site:example.com",
                "https://www.google.com/search?q=site%3Aexample.com",
            ),
            // Non-host paths, queries, unsupported schemes, userinfo, and malformed URLs stay searches.
            ("src/main.rs", "https://www.google.com/search?q=src%2Fmain.rs"),
            ("word?a=1.2", "https://www.google.com/search?q=word%3Fa%3D1.2"),
            (
                "ftp://ftp.example.com/file",
                "https://www.google.com/search?q=ftp%3A%2F%2Fftp.example.com%2Ffile",
            ),
            (
                "mailto:user@example.com",
                "https://www.google.com/search?q=mailto%3Auser%40example.com",
            ),
            (
                "user@example.com",
                "https://www.google.com/search?q=user%40example.com",
            ),
            (
                "javascript:alert(1)",
                "https://www.google.com/search?q=javascript%3Aalert%281%29",
            ),
            (
                "javascript://example.com/%0aalert(1)",
                "https://www.google.com/search?q=javascript%3A%2F%2Fexample.com%2F%250aalert%281%29",
            ),
            (
                "http://example.com foo",
                "https://www.google.com/search?q=http%3A%2F%2Fexample.com+foo",
            ),
            ("http://", "https://www.google.com/search?q=http%3A%2F%2F"),
            ("https://", "https://www.google.com/search?q=https%3A%2F%2F"),
            ("about:", "https://www.google.com/search?q=about%3A"),
            ("file://", "https://www.google.com/search?q=file%3A%2F%2F"),
            (".env", "https://www.google.com/search?q=.env"),
            ("..", "https://www.google.com/search?q=.."),
            ("foo.", "https://www.google.com/search?q=foo."),
            (".localhost", "https://www.google.com/search?q=.localhost"),
        ];

        for (input, expected) in cases {
            assert_eq!(normalize_browser_entry_input(input), expected, "{input}");
        }
    }

    #[test]
    fn resolved_link_destination_honors_config_and_keeps_mailto_external() {
        assert_eq!(
            resolved_link_destination(
                LinkOpenDestination::BrowserTab,
                LinkOpenRequest::Configured,
                "https://example.com",
            ),
            Some(if cfg!(feature = "webkit") {
                LinkOpenDestination::BrowserTab
            } else {
                LinkOpenDestination::DefaultBrowser
            })
        );
        assert_eq!(
            resolved_link_destination(
                LinkOpenDestination::DefaultBrowser,
                LinkOpenRequest::Destination(LinkOpenDestination::BrowserTab),
                "mailto:user@example.com",
            ),
            Some(LinkOpenDestination::DefaultBrowser)
        );
        for non_external in ["file:///etc/passwd", "/etc/passwd", "src/main.rs:42"] {
            assert_eq!(
                resolved_link_destination(
                    LinkOpenDestination::DefaultBrowser,
                    LinkOpenRequest::Configured,
                    non_external,
                ),
                None,
                "expected None for {non_external}"
            );
        }
    }

    #[test]
    fn resolved_link_destination_rejects_non_browser_file_requests() {
        for request in [LinkOpenRequest::DefaultApp, LinkOpenRequest::ShowInFolder] {
            assert_eq!(
                resolved_link_destination(
                    LinkOpenDestination::BrowserTab,
                    request,
                    "https://example.com",
                ),
                None
            );
        }
    }

    #[test]
    fn middle_click_tab_close_guards_against_pinned_renaming_and_outside_release() {
        assert!(super::can_middle_click_close_tab(false, false, true));
        assert!(!super::can_middle_click_close_tab(true, false, true));
        assert!(!super::can_middle_click_close_tab(false, true, true));
        assert!(!super::can_middle_click_close_tab(false, false, false));
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn moved_tab_survives_either_pane_closing_before_the_next_frame() {
        use super::{
            add_keybind_editor_tab_to_pane, create_pane, find_pane_internals, glib,
            move_tab_to_pane, retire_pane, tab_title, PaneCallbacks,
        };
        use crate::app_config::AppConfig;
        use gtk::prelude::*;
        use gtk4 as gtk;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        gtk::init().expect("GTK display required");
        let context = glib::MainContext::default();
        let shortcuts = Rc::new(default_shortcuts());
        let callbacks = || {
            let shortcuts = shortcuts.clone();
            Rc::new(PaneCallbacks {
                workspace_id: "test".to_string(),
                autostart_command: Rc::default(),
                suppress_next_autostart: Cell::new(false),
                initial_command: RefCell::new(None),
                on_split: Box::new(|_, _| {}),
                on_close_pane: Box::new(|_| {}),
                on_bell: Box::new(|_, _, _| {}),
                on_desktop_notification: Box::new(|_, _, _, _, _| {}),
                on_open_browser_here: Box::new(|_| {}),
                on_open_url_in_browser: Box::new(|_, _| {}),
                on_open_terminal_command: Box::new(|_, _, _| {}),
                on_open_keybinds: Box::new(|_| {}),
                current_shortcuts: Box::new(move || shortcuts.clone()),
                on_capture_shortcut: Rc::new(|_, _| Err(String::new())),
                on_pwd_changed: Box::new(|_| {}),
                on_empty: Box::new(|_, _| {}),
                on_state_changed: Box::new(|| {}),
                on_unread_changed: Box::new(|| {}),
                on_terminal_exited: Box::new(|_, _, _, _| {}),
                is_pane_visible: Box::new(|_| true),
                on_split_with_tab: Box::new(|_, _, _, _, _| {}),
                can_promote_tab_to_workspace: Box::new(|_, _| false),
                on_promote_tab_to_workspace: Box::new(|_, _| {}),
                current_config: Box::new(|| Rc::new(RefCell::new(AppConfig::default()))),
                workspace_for_pane: Box::new(|_| None),
                control_socket_path: None,
            })
        };

        for close_target in [false, true] {
            let source = create_pane(callbacks(), shortcuts.clone(), None, None, true);
            let target = create_pane(callbacks(), shortcuts.clone(), None, None, true);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            row.append(&source);
            row.append(&target);
            let window = gtk::Window::builder().child(&row).build();
            window.present();
            add_keybind_editor_tab_to_pane(
                source.upcast_ref(),
                shortcuts.clone(),
                Rc::new(|_, _| Err(String::new())),
            );
            let source_state = find_pane_internals(source.upcast_ref()).unwrap();
            let target_state = find_pane_internals(target.upcast_ref()).unwrap();
            let (tab_id, content) = {
                let tabs = source_state.tab_state.borrow();
                (tabs.tabs[0].id.clone(), tabs.tabs[0].content.clone())
            };
            while !content.is_mapped() {
                context.iteration(true);
            }
            let source_stack: gtk::Widget = source_state.content_stack.clone().upcast();

            assert!(move_tab_to_pane(
                source.upcast_ref(),
                &tab_id,
                target.upcast_ref()
            ));
            assert_eq!(content.parent(), Some(source_stack.clone()));
            assert!(tab_title(source.upcast_ref(), &tab_id).is_none());
            assert!(tab_title(target.upcast_ref(), &tab_id).is_some());

            // Closed before the frame that lets the content change stacks.
            retire_pane(if close_target { &target } else { &source }.upcast_ref());
            while content.parent().as_ref() == Some(&source_stack) {
                context.iteration(true);
            }
            if close_target {
                assert_eq!(content.parent(), None, "the tab closed with its pane");
            } else {
                assert_eq!(
                    target_state.content_stack.visible_child(),
                    Some(content.clone()),
                    "the tab outlived the pane it left"
                );
                assert!(content.is_visible());
            }
            window.close();
        }

        // Moved on twice more before the frame (A->B->C->B): the content
        // lands in B's stack once.
        let panes: Vec<gtk::Box> = (0..3)
            .map(|_| create_pane(callbacks(), shortcuts.clone(), None, None, true))
            .collect();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        for pane in &panes {
            row.append(pane);
        }
        let window = gtk::Window::builder().child(&row).build();
        window.present();
        add_keybind_editor_tab_to_pane(
            panes[0].upcast_ref(),
            shortcuts.clone(),
            Rc::new(|_, _| Err(String::new())),
        );
        let states: Vec<_> = panes
            .iter()
            .map(|pane| find_pane_internals(pane.upcast_ref()).unwrap())
            .collect();
        let (tab_id, content) = {
            let tabs = states[0].tab_state.borrow();
            (tabs.tabs[0].id.clone(), tabs.tabs[0].content.clone())
        };
        while !content.is_mapped() {
            context.iteration(true);
        }
        let source_stack: gtk::Widget = states[0].content_stack.clone().upcast();
        for (from, to) in [(0, 1), (1, 2), (2, 1)] {
            assert!(move_tab_to_pane(
                panes[from].upcast_ref(),
                &tab_id,
                panes[to].upcast_ref()
            ));
        }
        while content.parent().as_ref() == Some(&source_stack) {
            context.iteration(true);
        }
        for _ in 0..3 {
            context.iteration(false);
        }
        assert_eq!(
            content.parent(),
            Some(states[1].content_stack.clone().upcast())
        );
        assert_eq!(states[1].content_stack.pages().n_items(), 1);
        window.close();
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn retired_pane_releases_its_tab_contents_after_a_frame() {
        use super::{
            add_keybind_editor_tab_to_pane, create_pane, find_pane_internals, glib,
            move_tab_to_pane, retire_pane, PaneCallbacks,
        };
        use crate::app_config::AppConfig;
        use gtk::prelude::*;
        use gtk4 as gtk;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        gtk::init().expect("GTK display required");
        let context = glib::MainContext::default();
        let shortcuts = Rc::new(default_shortcuts());
        let callbacks = || {
            let shortcuts = shortcuts.clone();
            Rc::new(PaneCallbacks {
                workspace_id: "test".to_string(),
                autostart_command: Rc::default(),
                suppress_next_autostart: Cell::new(false),
                initial_command: RefCell::new(None),
                on_split: Box::new(|_, _| {}),
                on_close_pane: Box::new(|_| {}),
                on_bell: Box::new(|_, _, _| {}),
                on_desktop_notification: Box::new(|_, _, _, _, _| {}),
                on_open_browser_here: Box::new(|_| {}),
                on_open_url_in_browser: Box::new(|_, _| {}),
                on_open_terminal_command: Box::new(|_, _, _| {}),
                on_open_keybinds: Box::new(|_| {}),
                current_shortcuts: Box::new(move || shortcuts.clone()),
                on_capture_shortcut: Rc::new(|_, _| Err(String::new())),
                on_pwd_changed: Box::new(|_| {}),
                on_empty: Box::new(|_, _| {}),
                on_state_changed: Box::new(|| {}),
                on_unread_changed: Box::new(|| {}),
                on_terminal_exited: Box::new(|_, _, _, _| {}),
                is_pane_visible: Box::new(|_| true),
                on_split_with_tab: Box::new(|_, _, _, _, _| {}),
                can_promote_tab_to_workspace: Box::new(|_, _| false),
                on_promote_tab_to_workspace: Box::new(|_, _| {}),
                current_config: Box::new(|| Rc::new(RefCell::new(AppConfig::default()))),
                workspace_for_pane: Box::new(|_| None),
                control_socket_path: None,
            })
        };
        let wait_for_release = |content: &gtk::Widget| {
            let timeout = std::time::Duration::from_secs(2);
            let deadline = std::time::Instant::now() + timeout;
            // Wakes the blocking iteration below if nothing else does.
            glib::timeout_add_local_once(timeout, || {});
            while content.parent().is_some() {
                if std::time::Instant::now() >= deadline {
                    panic!("retired pane's content was never released from its stack");
                }
                context.iteration(true);
            }
        };

        let pane = create_pane(callbacks(), shortcuts.clone(), None, None, true);
        let window = gtk::Window::builder().child(&pane).build();
        window.present();
        add_keybind_editor_tab_to_pane(
            pane.upcast_ref(),
            shortcuts.clone(),
            Rc::new(|_, _| Err(String::new())),
        );
        let internals = find_pane_internals(pane.upcast_ref()).unwrap();
        let content = internals.tab_state.borrow().tabs[0].content.clone();
        while !content.is_mapped() {
            context.iteration(true);
        }

        retire_pane(pane.upcast_ref());
        assert!(
            content.parent().is_some(),
            "content is detached only after a frame without the pane"
        );
        wait_for_release(&content);
        assert_eq!(content.parent(), None);
        window.close();

        // A tab still in flight into a pane that was never shown, so has no
        // frame clock: its content, realized in the source's stack, must not
        // be unrealized by the retire itself.
        let source = create_pane(callbacks(), shortcuts.clone(), None, None, true);
        let target = create_pane(callbacks(), shortcuts.clone(), None, None, true);
        let stack = gtk::Stack::new();
        stack.add_child(&source);
        stack.add_child(&target);
        stack.set_visible_child(&source);
        let window = gtk::Window::builder().child(&stack).build();
        window.present();
        add_keybind_editor_tab_to_pane(
            source.upcast_ref(),
            shortcuts.clone(),
            Rc::new(|_, _| Err(String::new())),
        );
        let source_state = find_pane_internals(source.upcast_ref()).unwrap();
        let (tab_id, content) = {
            let tabs = source_state.tab_state.borrow();
            (tabs.tabs[0].id.clone(), tabs.tabs[0].content.clone())
        };
        while !content.is_mapped() {
            context.iteration(true);
        }
        assert!(target.frame_clock().is_none());
        let unrealized = Rc::new(Cell::new(false));
        content.connect_unrealize({
            let unrealized = unrealized.clone();
            move |_| unrealized.set(true)
        });

        assert!(move_tab_to_pane(
            source.upcast_ref(),
            &tab_id,
            target.upcast_ref()
        ));
        retire_pane(target.upcast_ref());
        assert!(
            !unrealized.get(),
            "in-flight content unrealized before a frame without it"
        );
        wait_for_release(&content);
        assert_eq!(content.parent(), None);
        window.close();
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn closing_the_active_tab_maps_only_its_replacement() {
        use super::{close_tab_in_pane, create_pane, find_pane_internals, glib, PaneCallbacks};
        use crate::app_config::AppConfig;
        use gtk::prelude::*;
        use gtk4 as gtk;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        crate::prepare_ghostty_runtime();
        gtk::init().expect("GTK display required");
        crate::terminal::init_ghostty();
        let context = glib::MainContext::default();
        let shortcuts = Rc::new(default_shortcuts());
        let callbacks = || {
            let shortcuts = shortcuts.clone();
            Rc::new(PaneCallbacks {
                workspace_id: "test".to_string(),
                autostart_command: Rc::default(),
                suppress_next_autostart: Cell::new(false),
                initial_command: RefCell::new(None),
                on_split: Box::new(|_, _| {}),
                on_close_pane: Box::new(|_| {}),
                on_bell: Box::new(|_, _, _| {}),
                on_desktop_notification: Box::new(|_, _, _, _, _| {}),
                on_open_browser_here: Box::new(|_| {}),
                on_open_url_in_browser: Box::new(|_, _| {}),
                on_open_terminal_command: Box::new(|_, _, _| {}),
                on_open_keybinds: Box::new(|_| {}),
                current_shortcuts: Box::new(move || shortcuts.clone()),
                on_capture_shortcut: Rc::new(|_, _| Err(String::new())),
                on_pwd_changed: Box::new(|_| {}),
                on_empty: Box::new(|_, _| {}),
                on_state_changed: Box::new(|| {}),
                on_unread_changed: Box::new(|| {}),
                on_terminal_exited: Box::new(|_, _, _, _| {}),
                is_pane_visible: Box::new(|_| true),
                on_split_with_tab: Box::new(|_, _, _, _, _| {}),
                can_promote_tab_to_workspace: Box::new(|_, _| false),
                on_promote_tab_to_workspace: Box::new(|_, _| {}),
                current_config: Box::new(|| Rc::new(RefCell::new(AppConfig::default()))),
                workspace_for_pane: Box::new(|_| None),
                control_socket_path: None,
            })
        };

        let pane = create_pane(callbacks(), shortcuts.clone(), None, None, true);
        let window = gtk::Window::builder().child(&pane).build();
        window.present();

        // Three terminal tabs: keybind tabs are one per pane, so this needs a
        // kind that can repeat.
        for _ in 0..3 {
            super::add_terminal_tab_to_pane(pane.upcast_ref());
        }

        let internals = find_pane_internals(pane.upcast_ref()).unwrap();
        let (first_content, replacement_id, replacement_content, closed_id, closed_content) = {
            let tabs = internals.tab_state.borrow();
            assert_eq!(tabs.tabs.len(), 3, "three terminal tabs");
            assert_eq!(
                tabs.active_tab.as_deref(),
                Some(tabs.tabs[2].id.as_str()),
                "the last tab added is active"
            );
            (
                tabs.tabs[0].content.clone(),
                tabs.tabs[1].id.clone(),
                tabs.tabs[1].content.clone(),
                tabs.tabs[2].id.clone(),
                tabs.tabs[2].content.clone(),
            )
        };
        // The first stack child is neither the tab being closed nor its
        // replacement, matching the reported flash (an unrelated tab briefly
        // mapped).
        assert_eq!(
            internals.content_stack.first_child(),
            Some(first_content.clone())
        );

        while !closed_content.is_mapped() {
            context.iteration(true);
        }

        let first_maps = Rc::new(Cell::new(0u32));
        let _first_map_id = first_content.connect_map({
            let first_maps = first_maps.clone();
            move |_| first_maps.set(first_maps.get() + 1)
        });
        let replacement_maps = Rc::new(Cell::new(0u32));
        let _replacement_map_id = replacement_content.connect_map({
            let replacement_maps = replacement_maps.clone();
            move |_| replacement_maps.set(replacement_maps.get() + 1)
        });

        assert!(close_tab_in_pane(pane.upcast_ref(), &closed_id));

        // Runs until the closed tab's content has left the stack (see
        // `terminal::remove_from_stack_after_repaint`).
        while closed_content.parent().is_some() {
            context.iteration(true);
        }
        for _ in 0..3 {
            context.iteration(false);
        }

        assert_eq!(
            first_maps.get(),
            0,
            "an unrelated tab must never be mapped while closing the active tab"
        );
        assert!(
            replacement_maps.get() >= 1,
            "the replacement tab must become visible"
        );
        assert_eq!(
            internals.content_stack.visible_child_name().as_deref(),
            Some(replacement_id.as_str())
        );

        window.close();
    }

    // A moved terminal must read hover focus from its new pane, and hovering
    // it must not take the focus from a tab rename in any pane: losing the
    // focus commits the half-typed name.
    #[test]
    #[ignore = "requires a graphical display and Ghostty resources"]
    fn moved_terminal_hover_focus_reads_its_new_pane_and_spares_renames() {
        use super::{
            add_keybind_editor_tab_to_pane, commit_active_tab_rename, create_pane,
            find_pane_internals, find_tab_rename_entry, glib, move_tab_to_pane, show_rename_dialog,
            PaneCallbacks,
        };
        use crate::app_config::AppConfig;
        use gtk::prelude::*;
        use gtk4 as gtk;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        crate::prepare_ghostty_runtime();
        gtk::init().expect("GTK display required");
        crate::terminal::init_ghostty();
        let context = glib::MainContext::default();
        let shortcuts = Rc::new(default_shortcuts());
        let callbacks = |hover_terminal_focus: bool| {
            let shortcuts = shortcuts.clone();
            let mut config = AppConfig::default();
            config.focus.hover_terminal_focus = hover_terminal_focus;
            let config = Rc::new(RefCell::new(config));
            Rc::new(PaneCallbacks {
                workspace_id: "test".to_string(),
                autostart_command: Rc::default(),
                suppress_next_autostart: Cell::new(false),
                initial_command: RefCell::new(None),
                on_split: Box::new(|_, _| {}),
                on_close_pane: Box::new(|_| {}),
                on_bell: Box::new(|_, _, _| {}),
                on_desktop_notification: Box::new(|_, _, _, _, _| {}),
                on_open_browser_here: Box::new(|_| {}),
                on_open_url_in_browser: Box::new(|_, _| {}),
                on_open_terminal_command: Box::new(|_, _, _| {}),
                on_open_keybinds: Box::new(|_| {}),
                current_shortcuts: Box::new(move || shortcuts.clone()),
                on_capture_shortcut: Rc::new(|_, _| Err(String::new())),
                on_pwd_changed: Box::new(|_| {}),
                on_empty: Box::new(|_, _| {}),
                on_state_changed: Box::new(|| {}),
                on_unread_changed: Box::new(|| {}),
                on_terminal_exited: Box::new(|_, _, _, _| {}),
                is_pane_visible: Box::new(|_| true),
                on_split_with_tab: Box::new(|_, _, _, _, _| {}),
                can_promote_tab_to_workspace: Box::new(|_, _| false),
                on_promote_tab_to_workspace: Box::new(|_, _| {}),
                current_config: Box::new(move || config.clone()),
                workspace_for_pane: Box::new(|_| None),
                control_socket_path: None,
            })
        };
        let wait_until = |what: &str, done: &dyn Fn() -> bool| {
            let timeout = std::time::Duration::from_secs(5);
            let deadline = std::time::Instant::now() + timeout;
            // Wakes the blocking iteration below if nothing else does.
            glib::timeout_add_local_once(timeout, || {});
            while !done() {
                assert!(std::time::Instant::now() < deadline, "{what}");
                context.iteration(true);
            }
        };
        let add_renameable_tab = |pane: &gtk::Box| {
            add_keybind_editor_tab_to_pane(
                pane.upcast_ref(),
                shortcuts.clone(),
                Rc::new(|_, _| Err(String::new())),
            );
        };

        // Only the new pane's config enables hover focus.
        let source = create_pane(callbacks(false), shortcuts.clone(), None, None, true);
        let target = create_pane(callbacks(true), shortcuts.clone(), None, None, true);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        row.append(&source);
        row.append(&target);
        let window = gtk::Window::builder().child(&row).build();
        window.present();
        super::add_terminal_tab_to_pane(source.upcast_ref());

        let source_state = find_pane_internals(source.upcast_ref()).unwrap();
        let target_state = find_pane_internals(target.upcast_ref()).unwrap();
        let (moved_id, moved_content) = {
            let tabs = source_state.tab_state.borrow();
            (tabs.tabs[0].id.clone(), tabs.tabs[0].content.clone())
        };
        let mut widgets = vec![moved_content.clone()];
        let gl_area = std::iter::from_fn(|| {
            let widget = widgets.pop()?;
            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                widgets.push(current);
            }
            Some(widget)
        })
        .find_map(|widget| widget.downcast::<gtk::GLArea>().ok())
        .expect("terminal GLArea");
        let hover = || {
            let controllers = gl_area.observe_controllers();
            for motion in (0..controllers.n_items())
                .filter_map(|index| controllers.item(index))
                .filter_map(|item| item.downcast::<gtk::EventControllerMotion>().ok())
            {
                motion.emit_by_name::<()>("enter", &[&1.0f64, &1.0f64]);
            }
        };
        let focused_entry = || {
            GtkWindowExt::focus(&window).and_then(|focus| focus.ancestor(gtk::Entry::static_type()))
        };
        wait_until("the terminal never mapped", &|| moved_content.is_mapped());
        add_renameable_tab(&source);
        add_renameable_tab(&target);

        assert!(move_tab_to_pane(
            source.upcast_ref(),
            &moved_id,
            target.upcast_ref()
        ));
        wait_until("the moved terminal never mapped in its new pane", &|| {
            gl_area.is_mapped()
                && moved_content.parent() == Some(target_state.content_stack.clone().upcast())
        });

        GtkWindowExt::set_focus(&window, gtk::Widget::NONE);
        hover();
        assert_eq!(
            GtkWindowExt::focus(&window),
            Some(gl_area.clone().upcast()),
            "the moved terminal still reads hover focus from its old pane"
        );

        for (pane, state) in [("new", &target_state), ("old", &source_state)] {
            let (renamed_id, renamed_label) = {
                let tabs = state.tab_state.borrow();
                let tab = tabs.tabs.iter().find(|tab| tab.id != moved_id).unwrap();
                (tab.id.clone(), tab.title_label.clone())
            };
            show_rename_dialog(
                &state.tab_strip,
                &renamed_label,
                &state.tab_state,
                &renamed_id,
                &state.callbacks,
            );
            let entry = find_tab_rename_entry(&state.tab_strip).expect("rename entry");
            assert_eq!(
                focused_entry(),
                Some(entry.clone().upcast()),
                "the rename in the terminal's {pane} pane never got the focus"
            );
            hover();
            assert_eq!(
                focused_entry(),
                Some(entry.upcast()),
                "hover took the focus from a rename in the terminal's {pane} pane"
            );
            assert!(commit_active_tab_rename(&state.tab_state));
        }

        window.close();
    }

    // A moved browser tab reports its URI changes to its new pane's callbacks,
    // not to the pane it left. Checked on the slot the URI handler reads: a
    // page load needs WebKit's web process, whose sandbox CI runners refuse.
    #[test]
    #[ignore = "requires a graphical display"]
    fn moved_browser_tab_reports_to_its_new_pane() {
        use super::{create_pane, find_pane_internals, move_tab_to_pane, PaneCallbacks, TabKind};
        use crate::app_config::AppConfig;
        use gtk4 as gtk;
        use gtk4::prelude::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        gtk::init().expect("GTK display required");
        let shortcuts = Rc::new(default_shortcuts());
        let callbacks = || {
            let shortcuts = shortcuts.clone();
            let config = Rc::new(RefCell::new(AppConfig::default()));
            Rc::new(PaneCallbacks {
                workspace_id: "test".to_string(),
                autostart_command: Rc::default(),
                suppress_next_autostart: Cell::new(false),
                initial_command: RefCell::new(None),
                on_split: Box::new(|_, _| {}),
                on_close_pane: Box::new(|_| {}),
                on_bell: Box::new(|_, _, _| {}),
                on_desktop_notification: Box::new(|_, _, _, _, _| {}),
                on_open_browser_here: Box::new(|_| {}),
                on_open_url_in_browser: Box::new(|_, _| {}),
                on_open_terminal_command: Box::new(|_, _, _| {}),
                on_open_keybinds: Box::new(|_| {}),
                current_shortcuts: Box::new(move || shortcuts.clone()),
                on_capture_shortcut: Rc::new(|_, _| Err(String::new())),
                on_pwd_changed: Box::new(|_| {}),
                on_empty: Box::new(|_, _| {}),
                on_state_changed: Box::new(|| {}),
                on_unread_changed: Box::new(|| {}),
                on_terminal_exited: Box::new(|_, _, _, _| {}),
                is_pane_visible: Box::new(|_| true),
                on_split_with_tab: Box::new(|_, _, _, _, _| {}),
                can_promote_tab_to_workspace: Box::new(|_, _| false),
                on_promote_tab_to_workspace: Box::new(|_, _| {}),
                current_config: Box::new(move || config.clone()),
                workspace_for_pane: Box::new(|_| None),
                control_socket_path: None,
            })
        };
        let source = create_pane(callbacks(), shortcuts.clone(), None, None, true);
        let target = create_pane(callbacks(), shortcuts.clone(), None, None, true);
        super::add_browser_tab_to_pane(source.upcast_ref());
        let moved_id = find_pane_internals(source.upcast_ref())
            .unwrap()
            .tab_state
            .borrow()
            .tabs[0]
            .id
            .clone();
        assert!(move_tab_to_pane(
            source.upcast_ref(),
            &moved_id,
            target.upcast_ref()
        ));

        let target_state = find_pane_internals(target.upcast_ref()).unwrap();
        let tab_state = target_state.tab_state.borrow();
        let TabKind::Browser { state } = &tab_state.tabs[0].kind else {
            panic!("the moved tab is not a browser");
        };
        assert!(
            Rc::ptr_eq(&state.callbacks.borrow(), &target_state.callbacks),
            "the moved tab still reports to the pane it left"
        );
    }

    #[cfg(feature = "webkit")]
    #[test]
    fn prepare_private_webkit_dir_creates_0700_dir_and_rejects_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let created =
            super::prepare_private_webkit_dir(Some(temp.path().to_path_buf()), "webkit-data")
                .expect("private webkit dir");
        let created_path = std::path::Path::new(&created);
        assert_eq!(created_path, temp.path().join("limux").join("webkit-data"));
        let mode = std::fs::symlink_metadata(created_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);

        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("outside dir");
        let symlink_leaf = temp.path().join("limux").join("webkit-cache");
        std::os::unix::fs::symlink(&outside, &symlink_leaf).expect("symlink");
        assert!(
            super::prepare_private_webkit_dir(Some(temp.path().to_path_buf()), "webkit-cache",)
                .is_none(),
            "symlinked webkit cache leaf must be rejected"
        );
    }

    #[test]
    fn browser_load_state_cancels_first_map_after_explicit_navigation() {
        let default_state = super::BrowserLoadState::new(None);
        assert_eq!(
            default_state.take_first_map_uri().as_deref(),
            Some("about:blank")
        );
        assert_eq!(default_state.take_first_map_uri(), None);

        let restored = super::BrowserLoadState::new(Some("https://restored.example/docs"));
        assert!(!restored.accept_notified_uri(""));
        assert!(!restored.accept_notified_uri("about:blank"));
        restored.record_explicit_navigation("https://explicit.example/page", None);
        assert_eq!(
            restored.take_first_map_uri(),
            None,
            "first map must not overwrite an explicit pre-map navigation"
        );
        assert!(
            !restored.accept_notified_uri("about:blank"),
            "transient blank notifications must not clobber explicit pre-map target"
        );
        assert!(restored.accept_notified_uri("https://explicit.example/page"));
        assert!(
            !restored.accept_notified_uri(""),
            "transient empty notifications must not clear the current URL"
        );
        assert!(restored.accept_notified_uri("about:blank"));

        let restored_to_blank = super::BrowserLoadState::new(Some("https://restored.example/old"));
        restored_to_blank.record_explicit_navigation("about:blank", Some("about:blank"));
        assert_eq!(restored_to_blank.take_first_map_uri(), None);
        assert!(restored_to_blank.accept_notified_uri("about:blank"));
    }

    #[test]
    fn browser_load_state_post_map_same_uri_does_not_wedge_restoring() {
        let state = super::BrowserLoadState::new(Some("https://example.com"));
        let _ = state.take_first_map_uri();
        assert!(state.accept_notified_uri("https://example.com"));

        // Navigating an already-mapped non-blank page to the same URL does not
        // emit notify::uri; restoring must stay false so a later about:blank works.
        state.record_explicit_navigation("https://example.com", Some("https://example.com"));
        assert!(state.accept_notified_uri("about:blank"));
    }

    #[test]
    fn browser_load_state_failed_load_clears_restoring() {
        let state = super::BrowserLoadState::new(Some("https://unreachable.invalid"));
        assert!(!state.accept_notified_uri("about:blank"));
        state.clear_restoring();
        assert!(state.accept_notified_uri("about:blank"));
    }

    #[test]
    #[ignore = "requires GTK; exercised by xvfb-smoke-test.sh"]
    fn pane_summaries_for_widgets_preserves_caller_leaf_order() {
        use super::{create_pane, pane_summaries_for_widgets, retire_pane, PaneCallbacks};
        use crate::app_config::AppConfig;
        use gtk4 as gtk;
        use gtk4::prelude::Cast;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        if gtk::init().is_err() {
            return;
        }
        let shortcuts = Rc::new(default_shortcuts());
        let make_callbacks = || {
            let shortcuts = shortcuts.clone();
            let config = Rc::new(RefCell::new(AppConfig::default()));
            Rc::new(PaneCallbacks {
                workspace_id: "swap-order-test".to_string(),
                autostart_command: Rc::default(),
                suppress_next_autostart: Cell::new(false),
                initial_command: RefCell::new(None),
                on_split: Box::new(|_, _| {}),
                on_close_pane: Box::new(|_| {}),
                on_bell: Box::new(|_, _, _| {}),
                on_desktop_notification: Box::new(|_, _, _, _, _| {}),
                on_open_browser_here: Box::new(|_| {}),
                on_open_url_in_browser: Box::new(|_, _| {}),
                on_open_terminal_command: Box::new(|_, _, _| {}),
                on_open_keybinds: Box::new(|_| {}),
                current_shortcuts: Box::new(move || shortcuts.clone()),
                on_capture_shortcut: Rc::new(|_, _| Err(String::new())),
                on_pwd_changed: Box::new(|_| {}),
                on_empty: Box::new(|_, _| {}),
                on_state_changed: Box::new(|| {}),
                on_unread_changed: Box::new(|| {}),
                on_terminal_exited: Box::new(|_, _, _, _| {}),
                is_pane_visible: Box::new(|_| true),
                on_split_with_tab: Box::new(|_, _, _, _, _| {}),
                can_promote_tab_to_workspace: Box::new(|_, _| false),
                on_promote_tab_to_workspace: Box::new(|_, _| {}),
                current_config: Box::new(move || config.clone()),
                workspace_for_pane: Box::new(|_| None),
                control_socket_path: None,
            })
        };

        let first: gtk::Widget =
            create_pane(make_callbacks(), shortcuts.clone(), None, None, true).upcast();
        let second: gtk::Widget =
            create_pane(make_callbacks(), shortcuts, None, None, true).upcast();
        let initial = pane_summaries_for_widgets(&[first.clone(), second.clone()]);
        assert_eq!(initial.len(), 2);
        assert!(initial[0].pane_id < initial[1].pane_id);

        let swapped = pane_summaries_for_widgets(&[second.clone(), first.clone()]);
        assert_eq!(
            swapped.iter().map(|p| p.pane_id).collect::<Vec<_>>(),
            vec![initial[1].pane_id, initial[0].pane_id]
        );

        retire_pane(&first);
        retire_pane(&second);
    }

    #[cfg(feature = "webkit")]
    #[test]
    #[ignore = "requires a graphical display"]
    fn configure_browser_settings_disables_popups_file_access_and_clipboard() {
        gtk4::init().expect("GTK display required");
        let settings = webkit6::Settings::new();
        super::configure_browser_settings(&settings);
        assert!(settings.enables_developer_extras());
        assert!(!settings.is_javascript_can_open_windows_automatically());
        assert!(!settings.allows_file_access_from_file_urls());
        assert!(!settings.allows_universal_access_from_file_urls());
        assert!(!settings.is_javascript_can_access_clipboard());
    }

    #[cfg(feature = "webkit")]
    #[test]
    #[ignore = "requires a graphical display"]
    fn pre_map_browser_navigation_survives_first_map() {
        use super::{
            add_browser_tab_to_pane_with_uri, create_pane, find_pane_internals, glib,
            navigate_browser_surface, PaneCallbacks, TabKind,
        };
        use crate::app_config::AppConfig;
        use gtk4 as gtk;
        use gtk4::prelude::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        if std::env::var_os("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS").is_none() {
            std::env::set_var("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS", "1");
        }
        gtk::init().expect("GTK display required");
        let context = glib::MainContext::default();
        let shortcuts = Rc::new(default_shortcuts());
        let config = Rc::new(RefCell::new(AppConfig::default()));
        let callbacks = Rc::new(PaneCallbacks {
            workspace_id: "test".to_string(),
            autostart_command: Rc::default(),
            suppress_next_autostart: Cell::new(false),
            initial_command: RefCell::new(None),
            on_split: Box::new(|_, _| {}),
            on_close_pane: Box::new(|_| {}),
            on_bell: Box::new(|_, _, _| {}),
            on_desktop_notification: Box::new(|_, _, _, _, _| {}),
            on_open_browser_here: Box::new(|_| {}),
            on_open_url_in_browser: Box::new(|_, _| {}),
            on_open_terminal_command: Box::new(|_, _, _| {}),
            on_open_keybinds: Box::new(|_| {}),
            current_shortcuts: Box::new({
                let shortcuts = shortcuts.clone();
                move || shortcuts.clone()
            }),
            on_capture_shortcut: Rc::new(|_, _| Err(String::new())),
            on_pwd_changed: Box::new(|_| {}),
            on_empty: Box::new(|_, _| {}),
            on_state_changed: Box::new(|| {}),
            on_unread_changed: Box::new(|| {}),
            on_terminal_exited: Box::new(|_, _, _, _| {}),
            is_pane_visible: Box::new(|_| true),
            on_split_with_tab: Box::new(|_, _, _, _, _| {}),
            can_promote_tab_to_workspace: Box::new(|_, _| false),
            on_promote_tab_to_workspace: Box::new(|_, _| {}),
            current_config: Box::new(move || config.clone()),
            workspace_for_pane: Box::new(|_| None),
            control_socket_path: None,
        });

        let pane = create_pane(callbacks, shortcuts, None, None, true);
        add_browser_tab_to_pane_with_uri(pane.upcast_ref(), Some("https://restored.invalid/old"));

        let target_url = "data:text/plain,explicit-pre-map";
        assert!(navigate_browser_surface(pane.upcast_ref(), None, target_url).is_some());

        let window = gtk::Window::builder().child(&pane).build();
        window.present();

        let internals = find_pane_internals(pane.upcast_ref()).unwrap();
        let content = internals.tab_state.borrow().tabs[0].content.clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !content.is_mapped()
            || !matches!(
                &internals.tab_state.borrow().tabs[0].kind,
                TabKind::Browser { state } if matches!(state.handles, super::BrowserHandles::Ready(_))
            )
        {
            assert!(
                std::time::Instant::now() < deadline,
                "browser never mapped and resolved"
            );
            context.iteration(true);
        }
        while context.iteration(false) {}

        let tab_state = internals.tab_state.borrow();
        let TabKind::Browser { state } = &tab_state.tabs[0].kind else {
            panic!("expected browser tab");
        };
        let super::BrowserHandles::Ready(handles) = &state.handles else {
            panic!("expected available browser");
        };
        assert_eq!(handles.load_state.take_first_map_uri(), None);
        assert_eq!(state.uri.borrow().as_deref(), Some(target_url));
        assert_eq!(handles.url_entry.text().as_str(), target_url);
        assert_eq!(
            webkit6::prelude::WebViewExt::uri(&handles.webview).as_deref(),
            Some(target_url)
        );
        // Upgraded pending container drops its temporary focus stop and
        // responds to tab-drag targeting toggles on the nested WebView.
        assert!(!content.is_focusable());
        super::set_browser_targeting_enabled(&internals.content_stack, false);
        assert!(!handles.webview.can_target());
        super::set_browser_targeting_enabled(&internals.content_stack, true);
        assert!(handles.webview.can_target());
        drop(tab_state);
        window.close();
    }

    #[cfg(feature = "webkit")]
    #[test]
    #[ignore = "requires a graphical display"]
    fn browser_back_and_forward_report_destination_uri_immediately() {
        use super::{
            add_browser_tab_to_pane_with_uri, browser_target_for_surface, create_pane,
            find_pane_internals, glib, navigate_browser_surface, PaneCallbacks, TabKind,
        };
        use crate::app_config::AppConfig;
        use gtk4 as gtk;
        use gtk4::prelude::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        if std::env::var_os("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS").is_none() {
            std::env::set_var("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS", "1");
        }
        gtk::init().expect("GTK display required");
        let context = glib::MainContext::default();
        let shortcuts = Rc::new(default_shortcuts());
        let config = Rc::new(RefCell::new(AppConfig::default()));
        let state_changes = Rc::new(Cell::new(0usize));
        let state_changes_cb = state_changes.clone();
        let callbacks = Rc::new(PaneCallbacks {
            workspace_id: "test".to_string(),
            autostart_command: Rc::default(),
            suppress_next_autostart: Cell::new(false),
            initial_command: RefCell::new(None),
            on_split: Box::new(|_, _| {}),
            on_close_pane: Box::new(|_| {}),
            on_bell: Box::new(|_, _, _| {}),
            on_desktop_notification: Box::new(|_, _, _, _, _| {}),
            on_open_browser_here: Box::new(|_| {}),
            on_open_url_in_browser: Box::new(|_, _| {}),
            on_open_terminal_command: Box::new(|_, _, _| {}),
            on_open_keybinds: Box::new(|_| {}),
            current_shortcuts: Box::new({
                let shortcuts = shortcuts.clone();
                move || shortcuts.clone()
            }),
            on_capture_shortcut: Rc::new(|_, _| Err(String::new())),
            on_pwd_changed: Box::new(|_| {}),
            on_empty: Box::new(|_, _| {}),
            on_state_changed: Box::new(move || {
                state_changes_cb.set(state_changes_cb.get() + 1);
            }),
            on_unread_changed: Box::new(|| {}),
            on_terminal_exited: Box::new(|_, _, _, _| {}),
            is_pane_visible: Box::new(|_| true),
            on_split_with_tab: Box::new(|_, _, _, _, _| {}),
            can_promote_tab_to_workspace: Box::new(|_, _| false),
            on_promote_tab_to_workspace: Box::new(|_, _| {}),
            current_config: Box::new(move || config.clone()),
            workspace_for_pane: Box::new(|_| None),
            control_socket_path: None,
        });

        let first_url = "data:text/plain,first";
        let second_url = "data:text/plain,second";
        let pane = create_pane(callbacks, shortcuts, None, None, true);
        add_browser_tab_to_pane_with_uri(pane.upcast_ref(), Some(first_url));

        let window = gtk::Window::builder().child(&pane).build();
        window.present();

        let internals = find_pane_internals(pane.upcast_ref()).unwrap();
        let wait_until = |pred: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !pred() {
                assert!(std::time::Instant::now() < deadline, "timed out");
                context.iteration(true);
            }
        };
        wait_until(&|| {
            matches!(
                &internals.tab_state.borrow().tabs[0].kind,
                TabKind::Browser { state } if matches!(state.handles, super::BrowserHandles::Ready(_))
            )
        });
        let webview = {
            let tab_state = internals.tab_state.borrow();
            let TabKind::Browser { state } = &tab_state.tabs[0].kind else {
                panic!("expected browser tab");
            };
            let super::BrowserHandles::Ready(handles) = &state.handles else {
                panic!("expected available browser");
            };
            handles.webview.clone()
        };

        wait_until(&|| {
            webkit6::prelude::WebViewExt::uri(&webview).as_deref() == Some(first_url)
                && !webkit6::prelude::WebViewExt::is_loading(&webview)
        });

        assert!(navigate_browser_surface(pane.upcast_ref(), None, second_url).is_some());
        wait_until(&|| {
            webkit6::prelude::WebViewExt::uri(&webview).as_deref() == Some(second_url)
                && webkit6::prelude::WebViewExt::can_go_back(&webview)
                && !webkit6::prelude::WebViewExt::is_loading(&webview)
        });

        let (_, _, target) = browser_target_for_surface(pane.upcast_ref(), None).unwrap();
        let before = state_changes.get();
        assert!(target.go_back());
        // Must report destination URL immediately before async WebProcess IPC finishes.
        assert_eq!(target.current_uri().as_deref(), Some(first_url));
        assert!(state_changes.get() > before);

        wait_until(&|| {
            webkit6::prelude::WebViewExt::uri(&webview).as_deref() == Some(first_url)
                && webkit6::prelude::WebViewExt::can_go_forward(&webview)
                && !webkit6::prelude::WebViewExt::is_loading(&webview)
        });

        let before = state_changes.get();
        assert!(target.go_forward());
        assert_eq!(target.current_uri().as_deref(), Some(second_url));
        assert!(state_changes.get() > before);

        window.close();
    }

    #[test]
    fn empty_tab_strip_press_only_opens_tab_on_double_click() {
        assert!(!super::should_claim_empty_strip_press(1));
        assert!(super::should_claim_empty_strip_press(2));
        assert!(super::should_claim_empty_strip_press(3));

        assert!(!super::should_open_tab_on_empty_strip_press(1));
        assert!(super::should_open_tab_on_empty_strip_press(2));
        assert!(!super::should_open_tab_on_empty_strip_press(3));
    }

    #[test]
    #[ignore = "requires a graphical display and Ghostty resources"]
    fn double_clicking_empty_tab_strip_opens_and_focuses_terminal_tab() {
        use super::{create_pane, find_pane_internals, PaneCallbacks};
        use crate::app_config::AppConfig;
        use crate::shortcut_config::default_shortcuts;
        use crate::terminal;
        use gtk4 as gtk;
        use gtk4::glib;
        use gtk4::prelude::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        crate::prepare_ghostty_runtime();
        gtk::init().expect("GTK display required");
        terminal::init_ghostty();

        let shortcuts = Rc::new(default_shortcuts());
        let config = Rc::new(RefCell::new(AppConfig::default()));
        let callbacks = Rc::new(PaneCallbacks {
            workspace_id: "ws-1".to_string(),
            autostart_command: Rc::new(RefCell::new(None)),
            suppress_next_autostart: Cell::new(false),
            initial_command: RefCell::new(None),
            on_split: Box::new(|_, _| {}),
            on_close_pane: Box::new(|_| {}),
            on_bell: Box::new(|_, _, _| {}),
            on_desktop_notification: Box::new(|_, _, _, _, _| {}),
            on_open_browser_here: Box::new(|_| {}),
            on_open_url_in_browser: Box::new(|_, _| {}),
            on_open_terminal_command: Box::new(|_, _, _| {}),
            on_open_keybinds: Box::new(|_| {}),
            current_shortcuts: Box::new({
                let shortcuts = shortcuts.clone();
                move || shortcuts.clone()
            }),
            on_capture_shortcut: Rc::new({
                let shortcuts = shortcuts.clone();
                move |_, _| Ok((*shortcuts).clone())
            }),
            on_pwd_changed: Box::new(|_| {}),
            on_empty: Box::new(|_, _| {}),
            on_state_changed: Box::new(|| {}),
            on_unread_changed: Box::new(|| {}),
            on_terminal_exited: Box::new(|_, _, _, _| {}),
            is_pane_visible: Box::new(|_| true),
            on_split_with_tab: Box::new(|_, _, _, _, _| {}),
            can_promote_tab_to_workspace: Box::new(|_, _| false),
            on_promote_tab_to_workspace: Box::new(|_, _| {}),
            current_config: Box::new(move || config.clone()),
            workspace_for_pane: Box::new(|_| Some("ws-1".to_string())),
            control_socket_path: None,
        });

        let pane = create_pane(callbacks, shortcuts, None, None, false);
        let internals = find_pane_internals(pane.upcast_ref()).expect("registered pane");
        let window = gtk::Window::builder()
            .default_width(800)
            .default_height(400)
            .child(&pane)
            .build();
        window.present();

        let context = glib::MainContext::default();
        let pump_until = |pred: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !pred() {
                assert!(std::time::Instant::now() < deadline, "timed out");
                while context.pending() {
                    context.iteration(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        pump_until(&|| pane.is_mapped() && pane.width() > 0);

        let filler = internals
            .tab_strip
            .next_sibling()
            .and_downcast::<gtk::WindowHandle>()
            .expect("empty tab strip filler should be a WindowHandle");
        let controllers = filler.observe_controllers();
        let mut capture_click = None;
        for index in 0..controllers.n_items() {
            let Some(controller) = controllers
                .item(index)
                .and_downcast::<gtk::EventController>()
            else {
                continue;
            };
            if let Ok(click) = controller.clone().downcast::<gtk::GestureClick>() {
                if click.propagation_phase() == gtk::PropagationPhase::Capture
                    && click.button() == gtk::gdk::BUTTON_PRIMARY
                {
                    capture_click = Some(click);
                    continue;
                }
            }
            assert_ne!(
                controller.propagation_phase(),
                gtk::PropagationPhase::Capture,
                "WindowHandle internal controller must not preempt Capture phase"
            );
        }
        let capture_click = capture_click.expect("capture-phase primary GestureClick on filler");
        let was_maximized = window.is_maximized();

        assert_eq!(internals.tab_state.borrow().tabs.len(), 1);
        let first_tab_id = internals
            .tab_state
            .borrow()
            .active_tab
            .clone()
            .expect("initial active tab");

        // Single click and triple click do not open a new tab.
        capture_click.emit_by_name::<()>("pressed", &[&1i32, &10.0f64, &10.0f64]);
        capture_click.emit_by_name::<()>("pressed", &[&3i32, &10.0f64, &10.0f64]);
        while context.pending() {
            context.iteration(false);
        }
        assert_eq!(internals.tab_state.borrow().tabs.len(), 1);

        // Double click opens a second terminal tab, activates it, and focuses it.
        capture_click.emit_by_name::<()>("pressed", &[&2i32, &10.0f64, &10.0f64]);
        pump_until(&|| internals.tab_state.borrow().tabs.len() == 2);

        let second_tab_id = internals
            .tab_state
            .borrow()
            .active_tab
            .clone()
            .expect("second active tab");
        assert_ne!(second_tab_id, first_tab_id);
        let second_content = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == second_tab_id)
            .expect("second tab entry")
            .content
            .clone();
        pump_until(&|| {
            gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focused| {
                focused == second_content || focused.is_ancestor(&second_content)
            })
        });
        assert_eq!(window.is_maximized(), was_maximized);

        window.close();
    }
}
