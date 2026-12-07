use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::gdk::prelude::ToplevelExt;
use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use gtk4 as gtk;
use libadwaita as adw;

use crate::app_config;
use crate::control_bridge::{
    BridgeError, ControlCommand, PaneCreateDirection as BridgePaneCreateDirection, PaneCreateType,
    WorkspaceTarget,
};
use crate::gui_hooks::{GuiHookContext, GuiHookEvent};
use crate::keybind_editor;
use crate::layout_state::{
    self, AppSessionState, LayoutNodeState, LoadedSession, PaneState, WorkspaceState,
};
use crate::pane::{self, PaneCallbacks};
use crate::settings_editor;
use crate::shortcut_config::{
    self, EditableCapturePolicy, ResolvedShortcutConfig, ShortcutCommand, ShortcutId,
};
use crate::split_tree::{self, SplitTreeContainer};
use crate::workspace_color::{self, WorkspaceColor};
use crate::workspace_group::{Placement, RowRef, SidebarLayout};

mod gui_hooks;
mod navigation_notifications;
mod session_persistence;
mod sidebar_groups;
pub(crate) use navigation_notifications::find_gl_area;
use navigation_notifications::*;
pub(crate) use session_persistence::request_session_save;
use session_persistence::*;

const PANE_CREATE_COMMAND_READY_INTERVAL_MS: u64 = 50;
const PANE_CREATE_COMMAND_READY_ATTEMPTS: u32 = 40;
const SESSION_SAVE_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

struct Workspace {
    id: String,
    name: String,
    /// The root widget in the content stack for this workspace.
    root: gtk::Widget,
    /// Manages the split tree data model and async widget rebuild.
    split_container: Rc<SplitTreeContainer>,
    /// The sidebar row widget.
    sidebar_row: gtk::ListBoxRow,
    /// Name label in sidebar row.
    name_label: gtk::Label,
    /// Favorite star button in sidebar row.
    favorite_button: gtk::Button,
    /// Notification dot in the sidebar row.
    notify_dot: gtk::Label,
    /// Notification message label in the sidebar row.
    notify_label: gtk::Label,
    /// Unread state for notifications without a tab target.
    unread: bool,
    /// True when the user explicitly marked this workspace unread via the context menu.
    manual_unread: bool,
    /// Cached `(unread, notify_label_visible)` applied to sidebar and top-bar widgets.
    unread_visual: Cell<Option<(bool, bool)>>,
    /// Background colour of the sidebar row, if the user picked one.
    color: Option<WorkspaceColor>,
    /// Last known working directory from the terminal (via OSC 7).
    cwd: Rc<RefCell<Option<String>>>,
    /// The folder path this workspace was opened with.
    folder_path: Option<String>,
    /// Command launched directly in every new terminal for this workspace.
    autostart_command: Rc<RefCell<Option<String>>>,
    /// Path label shown below workspace name in sidebar.
    path_label: gtk::Label,
    /// The workspace indicator pill in the top bar.
    indicator_button: gtk::Button,
    /// The unread dot inside the indicator pill.
    indicator_unread_dot: gtk::Label,
}

#[derive(Clone)]
struct FocusRestoreTarget {
    workspace_id: String,
    pane_id: u32,
    tab_id: String,
    pane_widget: glib::WeakRef<gtk::Widget>,
}

pub(crate) struct AppState {
    app: adw::Application,
    window: adw::ApplicationWindow,
    top_bar: Option<gtk::WindowHandle>,
    top_bar_content: Option<gtk::Box>,
    top_bar_minimize_btn: Option<gtk::Button>,
    top_bar_maximize_btn: Option<gtk::Button>,
    top_bar_close_btn: Option<gtk::Button>,
    sidebar_toggle: Option<gtk::ToggleButton>,
    top_bar_new_ws_btn_ref: Option<gtk::Button>,
    top_bar_open_folder_btn_ref: Option<gtk::Button>,
    top_bar_settings_btn: Option<gtk::Button>,
    sidebar_header: gtk::Box,
    sidebar_header_handle: gtk::WindowHandle,
    sidebar_drag_area: gtk::Box,
    top_bar_visible: bool,
    config: Rc<RefCell<app_config::AppConfig>>,
    css_provider: gtk::CssProvider,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    /// Kept in `sidebar.workspace_order()`; see `sidebar_groups::sync_sidebar`.
    workspaces: Vec<Workspace>,
    active_idx: usize,
    /// Sidebar order, favorites and groups.
    sidebar: SidebarLayout,
    /// Header rows of the groups in `sidebar`, by group id.
    group_headers: HashMap<String, sidebar_groups::GroupHeader>,
    last_focused_surface: Option<FocusRestoreTarget>,
    pending_focus_restore: Option<FocusRestoreTarget>,
    last_workspace_id: Option<String>,
    current_pane_by_workspace: HashMap<String, u32>,
    last_pane_by_workspace: HashMap<String, u32>,
    shortcuts: Rc<ResolvedShortcutConfig>,
    stack: gtk::Stack,
    sidebar_list: gtk::ListBox,
    sidebar_shell: gtk::Box,
    sidebar_handle: gtk::Box,
    new_ws_btn: gtk::Button,
    indicator_box: gtk::Box,
    indicator_scroll: gtk::ScrolledWindow,
    sidebar_animation: Option<adw::TimedAnimation>,
    sidebar_animation_guard: Option<crate::terminal::LayoutAnimationGuard>,
    sidebar_animation_epoch: u64,
    sidebar_expanded_width: i32,
    persistence_suspended: bool,
    save_queued: bool,
    session_save_timer: Option<glib::SourceId>,
    session_store: Result<Option<crate::session_store::SessionStore>, String>,
    session_save_waiters: Vec<std::sync::mpsc::Sender<crate::control_bridge::BridgeResult>>,
    session_save_notice: Option<String>,
    session_close_dialog_open: bool,
    session_close_pending: Option<PendingSessionClose>,
    close_after_recovery: bool,
    workspace_dragging: Option<String>,
    group_dragging: Option<String>,
    suppress_sidebar_row_selected: bool,
    desktop_notification_routes: HashMap<u32, DesktopNotificationRoute>,
    desktop_notification_route_order: VecDeque<u32>,
    desktop_notification_proxy: Option<gio::DBusProxy>,
    _theme_portal_signal: Option<gio::SignalSubscription>,
    _theme_gnome_settings: Option<gio::Settings>,
    _theme_gnome_signal: Option<glib::SignalHandlerId>,
    omarchy_theme_watcher: Option<crate::omarchy_theme::OmarchyThemeWatcher>,
    _reload_signal: Option<glib::SourceId>,
    _desktop_notification_token_signal: Option<gio::SignalSubscription>,
    _desktop_notification_action_signal: Option<gio::SignalSubscription>,
    _desktop_notification_closed_signal: Option<gio::SignalSubscription>,
    _gtk_decoration_layout_signal: Option<glib::SignalHandlerId>,
    compositor_provides_decorations: bool,
    control_server: Option<crate::control_bridge::ControlServerHandle>,
}

impl AppState {
    pub(crate) fn control_socket_path(&self) -> Option<PathBuf> {
        self.control_server
            .as_ref()
            .map(|server| server.socket_path().to_path_buf())
    }

    fn active_workspace(&self) -> Option<&Workspace> {
        self.workspaces.get(self.active_idx)
    }

    fn workspace_for_widget(&self, widget: &gtk::Widget) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|workspace| widget.is_ancestor(&workspace.root))
    }

    fn workspace_for_pane_widget(&self, widget: &gtk::Widget) -> Option<&Workspace> {
        self.workspace_for_widget(widget).or_else(|| {
            self.workspaces
                .iter()
                .find(|workspace| workspace.split_container.contains(widget))
        })
    }
}

fn workspace_ref(id: &str) -> String {
    format!("workspace:{id}")
}

fn pane_ref(id: u32) -> String {
    format!("pane:{id}")
}

fn surface_ref(id: &str) -> String {
    format!("surface:{id}")
}

fn pane_create_response_payload(
    workspace_id: &str,
    workspace_name: &str,
    surface: pane::SurfaceSummary,
) -> serde_json::Value {
    let surface_id = surface.surface_id;
    serde_json::json!({
        "workspace_id": workspace_id,
        "workspace_ref": workspace_ref(workspace_id),
        "workspace": {
            "id": workspace_id,
            "ref": workspace_ref(workspace_id),
            "workspace_id": workspace_id,
            "workspace_ref": workspace_ref(workspace_id),
            "title": workspace_name,
            "name": workspace_name,
        },
        "title": workspace_name,
        "name": workspace_name,
        "pane_id": surface.pane_id.to_string(),
        "pane_ref": pane_ref(surface.pane_id),
        "surface_id": surface_id.clone(),
        "surface_ref": surface_ref(&surface_id),
        "surface_title": surface.title,
        "surface_type": surface.kind,
        "ok": true,
    })
}

#[cfg(test)]
fn tail_lines(text: &str, max_lines: usize) -> String {
    if max_lines == 0 || text.is_empty() {
        return String::new();
    }
    let has_trailing_newline = text.ends_with('\n');
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    let mut kept: Vec<&str> = trimmed.split('\n').rev().take(max_lines).collect();
    kept.reverse();
    let mut out = kept.join("\n");
    if has_trailing_newline {
        out.push('\n');
    }
    out
}

fn send_response_after_terminal_command(
    method: &'static str,
    root_or_pane: gtk::Widget,
    surface_id: Option<String>,
    command: String,
    response: serde_json::Value,
    reply: std::sync::mpsc::Sender<Result<serde_json::Value, BridgeError>>,
) {
    let mut attempts = 0;
    let mut command_sent = false;
    let mut reply = Some(reply);

    let mut attempt = move || {
        if let Some((_, handle)) =
            pane::terminal_handle_for_surface(&root_or_pane, surface_id.as_deref()).or_else(|| {
                surface_id
                    .is_none()
                    .then(|| pane::terminal_handle_for_root(&root_or_pane))
                    .flatten()
            })
        {
            if !handle.health().realized {
                handle.realize_in_background();
            }
            if !command_sent {
                command_sent = handle.send_text(&command);
            }
            if command_sent && handle.send_key("Enter") {
                if let Some(reply) = reply.take() {
                    let _ = reply.send(Ok(response.clone()));
                }
                return glib::ControlFlow::Break;
            }
        }

        if attempts >= PANE_CREATE_COMMAND_READY_ATTEMPTS {
            if let Some(reply) = reply.take() {
                let label = surface_id.as_deref().unwrap_or("initial");
                let _ = reply.send(Err(BridgeError::internal(format!(
                    "{method} command target surface {label} never became writable"
                ))));
            }
            glib::ControlFlow::Break
        } else {
            attempts += 1;
            glib::ControlFlow::Continue
        }
    };

    if attempt().is_continue() {
        glib::timeout_add_local(
            std::time::Duration::from_millis(PANE_CREATE_COMMAND_READY_INTERVAL_MS),
            attempt,
        );
    }
}

fn normalize_workspace_handle(raw: &str) -> &str {
    raw.trim()
        .strip_prefix("workspace:")
        .unwrap_or_else(|| raw.trim())
}

fn normalize_pane_handle(raw: &str) -> &str {
    raw.trim()
        .strip_prefix("pane:")
        .unwrap_or_else(|| raw.trim())
}

fn parse_pane_handle(raw: &str) -> Option<u32> {
    normalize_pane_handle(raw).parse::<u32>().ok()
}

fn workspace_index_for_target(state: &AppState, target: &WorkspaceTarget) -> Option<usize> {
    match target {
        WorkspaceTarget::Active => (!state.workspaces.is_empty()).then_some(state.active_idx),
        WorkspaceTarget::Handle(handle) => {
            let normalized = normalize_workspace_handle(handle);
            state
                .workspaces
                .iter()
                .position(|workspace| workspace.id == normalized)
        }
        WorkspaceTarget::Name(name) => state
            .workspaces
            .iter()
            .position(|workspace| workspace.name == *name),
        WorkspaceTarget::Index(index) => (*index < state.workspaces.len()).then_some(*index),
    }
}

/// The error for a name that several workspaces share: picking one could send
/// input to the wrong terminal.
fn ambiguous_workspace_name(state: &AppState, target: &WorkspaceTarget) -> Option<BridgeError> {
    let WorkspaceTarget::Name(name) = target else {
        return None;
    };
    let ids: Vec<&str> = state
        .workspaces
        .iter()
        .filter(|workspace| workspace.name == *name)
        .map(|workspace| workspace.id.as_str())
        .collect();
    (ids.len() > 1).then(|| {
        BridgeError::invalid_params(format!(
            "several workspaces are named {name:?}; use the workspace id: {}",
            ids.join(", ")
        ))
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SurfaceTargetError {
    WorkspaceNotFound,
    SurfaceNotFound,
}

impl SurfaceTargetError {
    fn bridge_error(self, surface_not_found: &str) -> BridgeError {
        match self {
            Self::WorkspaceNotFound => BridgeError::not_found("workspace not found"),
            Self::SurfaceNotFound => BridgeError::not_found(surface_not_found),
        }
    }
}

/// The workspace a request acts on and, when it names a surface, that
/// surface's `(pane id, tab id)`, resolved once over the tabs it can act on.
/// A request scoped to a workspace looks there only. An unscoped one, which the
/// CLI sends for a named surface since a shell keeps the LIMUX_WORKSPACE_ID it
/// started with after its tab moves to another workspace, looks in every
/// workspace, the active one first.
fn control_request_target(
    state: &State,
    target: &WorkspaceTarget,
    surface_hint: Option<&str>,
    terminals_only: bool,
) -> Result<(usize, Option<(u32, String)>), SurfaceTargetError> {
    let requested = workspace_index_for_target(&state.borrow(), target)
        .ok_or(SurfaceTargetError::WorkspaceNotFound)?;
    let Some(surface_hint) = surface_hint else {
        return Ok((requested, None));
    };
    let scoped = !matches!(target, WorkspaceTarget::Active);
    match surface_tab_target(state, requested, scoped, surface_hint, terminals_only) {
        pane::HintResolution::Unique((index, pane_id, tab_id)) => {
            Ok((index, Some((pane_id, tab_id))))
        }
        pane::HintResolution::NotFound | pane::HintResolution::Ambiguous => {
            Err(SurfaceTargetError::SurfaceNotFound)
        }
    }
}

fn workspace_row(state: &AppState, index: usize, workspace: &Workspace) -> serde_json::Value {
    let group_id = state
        .sidebar
        .group_of(&workspace.id)
        .map(|group| group.id.as_str());
    workspace_row_with_group(state, index, workspace, group_id)
}

fn workspace_row_with_group(
    state: &AppState,
    index: usize,
    workspace: &Workspace,
    group_id: Option<&str>,
) -> serde_json::Value {
    let selected_idx = state.active_idx;
    let cwd = workspace.cwd.borrow().clone().unwrap_or_default();
    serde_json::json!({
        "index": index,
        "id": workspace.id.as_str(),
        "ref": workspace_ref(&workspace.id),
        "workspace_id": workspace.id.as_str(),
        "workspace_ref": workspace_ref(&workspace.id),
        "title": workspace.name.as_str(),
        "name": workspace.name.as_str(),
        "selected": index == selected_idx,
        "focused": index == selected_idx,
        "cwd": cwd,
        "color": workspace.color.map(WorkspaceColor::as_str),
        "group_id": group_id,
        "group_ref": group_id.map(sidebar_groups::group_ref),
    })
}

fn workspace_payload(state: &AppState, index: usize) -> Option<serde_json::Value> {
    let workspace = state.workspaces.get(index)?;
    Some(serde_json::json!({
        "workspace_id": workspace.id.as_str(),
        "workspace_ref": workspace_ref(&workspace.id),
        "workspace": workspace_row(state, index, workspace),
        "title": workspace.name.as_str(),
        "name": workspace.name.as_str(),
        "color": workspace.color.map(WorkspaceColor::as_str),
    }))
}

fn focused_surface_payload(state: &State) -> Option<serde_json::Value> {
    let (workspace_id, workspace_name, pane_widget) = {
        let app_state = state.borrow();
        let workspace = app_state.active_workspace()?;
        let pane_widget = find_focused_pane(state).map(|(_, pane_widget)| pane_widget)?;
        (workspace.id.clone(), workspace.name.clone(), pane_widget)
    };
    let surface = pane::active_surface_summary(&pane_widget)?;
    let mut payload = serde_json::Map::new();
    payload.insert(
        "workspace_id".to_string(),
        serde_json::Value::String(workspace_id.clone()),
    );
    payload.insert(
        "workspace_ref".to_string(),
        serde_json::Value::String(workspace_ref(&workspace_id)),
    );
    payload.insert(
        "title".to_string(),
        serde_json::Value::String(workspace_name.clone()),
    );
    payload.insert(
        "name".to_string(),
        serde_json::Value::String(workspace_name),
    );
    payload.insert(
        "pane_id".to_string(),
        serde_json::Value::String(surface.pane_id.to_string()),
    );
    payload.insert(
        "pane_ref".to_string(),
        serde_json::Value::String(pane_ref(surface.pane_id)),
    );
    payload.insert(
        "surface_id".to_string(),
        serde_json::Value::String(surface.surface_id.clone()),
    );
    payload.insert(
        "surface_ref".to_string(),
        serde_json::Value::String(surface_ref(&surface.surface_id)),
    );
    if !surface.title.is_empty() {
        payload.insert(
            "surface_title".to_string(),
            serde_json::Value::String(surface.title),
        );
    }
    payload.insert(
        "surface_type".to_string(),
        serde_json::Value::String(surface.kind),
    );
    if let Some(cwd) = surface.cwd.filter(|cwd| !cwd.is_empty()) {
        payload.insert("cwd".to_string(), serde_json::Value::String(cwd));
    }
    if let Some(uri) = surface.uri.filter(|uri| !uri.is_empty()) {
        payload.insert("uri".to_string(), serde_json::Value::String(uri));
    }
    Some(serde_json::Value::Object(payload))
}

fn focused_ids_for_workspace(state: &State, workspace_id: &str) -> (Option<u32>, Option<String>) {
    let is_active = {
        let app_state = state.borrow();
        app_state
            .active_workspace()
            .map(|workspace| workspace.id == workspace_id)
            .unwrap_or(false)
    };
    if !is_active {
        return (None, None);
    }

    let Some((_focused_workspace_id, pane_widget)) = find_focused_pane(state) else {
        return (None, None);
    };
    let Some((pane_id, tab_id)) = pane::active_pane_and_tab_id(&pane_widget) else {
        return (None, None);
    };
    (Some(pane_id), Some(format!("{pane_id}:{tab_id}")))
}

fn visible_workspace_pane_widgets(workspace: &Workspace) -> Vec<gtk::Widget> {
    workspace
        .split_container
        .panes()
        .into_iter()
        .filter(|widget| split_tree::is_visible_within_root(widget, &workspace.root))
        .collect()
}

fn workspace_pane_summaries(workspace: &Workspace) -> Vec<pane::PaneSummary> {
    let visible_panes = visible_workspace_pane_widgets(workspace);
    let summaries = pane::pane_summaries_for_widgets(&visible_panes);
    if summaries.is_empty() {
        pane::pane_summaries_for_root(&workspace.root)
    } else {
        summaries
    }
}

fn workspace_surface_summaries(workspace: &Workspace) -> Vec<pane::SurfaceSummary> {
    let visible_panes = visible_workspace_pane_widgets(workspace);
    let summaries = pane::surface_summaries_for_widgets(&visible_panes);
    if summaries.is_empty() {
        pane::surface_summaries_for_root(&workspace.root)
    } else {
        summaries
    }
}

fn control_pane_target(
    state: &State,
    index: usize,
    pane_hint: Option<&str>,
) -> Option<(gtk::Widget, u32)> {
    let (workspace_id, fallback_pane_id) = {
        let app_state = state.borrow();
        let workspace = &app_state.workspaces[index];
        (
            workspace.id.clone(),
            workspace_pane_summaries(workspace)
                .first()
                .map(|pane| pane.pane_id),
        )
    };
    let pane_id = match pane_hint {
        Some(hint) => parse_pane_handle(hint)?,
        None => focused_ids_for_workspace(state, &workspace_id)
            .0
            .or(fallback_pane_id)?,
    };
    Some((
        pane::pane_widget_for_workspace(&workspace_id, pane_id)?,
        pane_id,
    ))
}

fn control_surface_target(
    state: &State,
    index: usize,
    surface: Option<(u32, String)>,
) -> Option<(gtk::Widget, u32, String)> {
    if let Some((pane_id, tab_id)) = surface {
        let workspace_id = state.borrow().workspaces[index].id.clone();
        return Some((
            pane::pane_widget_for_workspace(&workspace_id, pane_id)?,
            pane_id,
            tab_id,
        ));
    }
    let (widget, pane_id) = control_pane_target(state, index, None)?;
    let tab_id = pane::active_tab_in_pane(&widget)?;
    Some((widget, pane_id, tab_id))
}

fn record_pane_focus_history(
    current_pane_by_workspace: &mut HashMap<String, u32>,
    last_pane_by_workspace: &mut HashMap<String, u32>,
    workspace_id: &str,
    pane_id: u32,
    seeded_previous: Option<u32>,
) {
    if let Some(seed) = seeded_previous {
        current_pane_by_workspace
            .entry(workspace_id.to_string())
            .or_insert(seed);
    }
    if let Some(previous) = current_pane_by_workspace.insert(workspace_id.to_string(), pane_id) {
        if previous != pane_id {
            last_pane_by_workspace.insert(workspace_id.to_string(), previous);
        }
    }
}

fn resolve_last_pane_target(
    current_pane_by_workspace: &HashMap<String, u32>,
    last_pane_by_workspace: &HashMap<String, u32>,
    workspace_id: &str,
    fallback_focused: Option<u32>,
) -> (Option<u32>, Option<u32>) {
    let current_focused = current_pane_by_workspace
        .get(workspace_id)
        .copied()
        .or(fallback_focused);
    let target_pane = last_pane_by_workspace
        .get(workspace_id)
        .copied()
        .filter(|id| Some(*id) != current_focused);
    (current_focused, target_pane)
}

fn note_workspace_pane_focus_with_seed(
    app_state: &mut AppState,
    workspace_id: &str,
    pane_id: u32,
    seeded_previous: Option<u32>,
) {
    record_pane_focus_history(
        &mut app_state.current_pane_by_workspace,
        &mut app_state.last_pane_by_workspace,
        workspace_id,
        pane_id,
        seeded_previous,
    );
}

fn note_workspace_pane_focus(app_state: &mut AppState, workspace_id: &str, pane_id: u32) {
    note_workspace_pane_focus_with_seed(app_state, workspace_id, pane_id, None);
}

fn focus_control_surface(state: &State, index: usize, pane: &gtk::Widget, tab_id: &str) -> bool {
    select_workspace_by_index(state, index);
    let existing_focused = {
        let (workspace_id, fallback_pane_id) = {
            let app_state = state.borrow();
            let workspace = &app_state.workspaces[index];
            (
                workspace.id.clone(),
                workspace_pane_summaries(workspace)
                    .first()
                    .map(|summary| summary.pane_id),
            )
        };
        focused_ids_for_workspace(state, &workspace_id)
            .0
            .or(fallback_pane_id)
    };
    let activated = pane::activate_tab_in_pane(pane, tab_id);
    if activated {
        let (container, workspace_id) = {
            let app_state = state.borrow();
            (
                app_state.workspaces[index].split_container.clone(),
                app_state.workspaces[index].id.clone(),
            )
        };
        if let Some((pane_id, _)) = pane::active_pane_and_tab_id(pane) {
            note_workspace_pane_focus_with_seed(
                &mut state.borrow_mut(),
                &workspace_id,
                pane_id,
                existing_focused,
            );
        }
        container.reveal_pane(pane);
        request_session_save(state);
    }
    activated
}

fn control_browser_target(
    state: &State,
    workspace_index: usize,
    surface: Option<(u32, String)>,
) -> Option<(
    serde_json::Value,
    gtk::Widget,
    Option<String>,
    String,
    pane::BrowserShortcutTarget,
)> {
    let app_state = state.borrow();
    let workspace = &app_state.workspaces[workspace_index];
    let resolved_surface = surface.or_else(|| {
        let pane_id = focused_ids_for_workspace(state, &workspace.id).0?;
        let pane_widget = pane::pane_widget_for_workspace(&workspace.id, pane_id)?;
        let active_tab = pane::active_tab_in_pane(&pane_widget)?;
        pane::browser_target_for_surface(&pane_widget, Some(&active_tab))
            .map(|_| (pane_id, active_tab))
    });
    let (pane_widget, tab_hint, (surface_id, title, target)) = match resolved_surface {
        Some((pane_id, tab_id)) => {
            let pane_widget = pane::pane_widget_for_workspace(&workspace.id, pane_id)?;
            let found = pane::browser_target_for_surface(&pane_widget, Some(&tab_id))?;
            (pane_widget, Some(tab_id), found)
        }
        None => {
            let found = pane::browser_target_for_root(&workspace.root)?;
            let (raw_pane, raw_tab) = found.0.split_once(':')?;
            let pane_id = raw_pane.parse::<u32>().ok()?;
            let pane_widget = pane::pane_widget_for_workspace(&workspace.id, pane_id)?;
            (pane_widget, Some(raw_tab.to_string()), found)
        }
    };
    Some((
        serde_json::json!({
            "workspace_id": workspace.id.as_str(),
            "workspace_ref": workspace_ref(&workspace.id),
            "surface_id": surface_id.as_str(),
            "surface_ref": surface_ref(&surface_id),
        }),
        pane_widget,
        tab_hint,
        title,
        target,
    ))
}

/// Resolve all terminal control operations through the same workspace-local target.
/// A surface resolved by [`control_request_target`] is used as is and never
/// falls back. With no surface, use the requested workspace's focused surface;
/// a focused browser is not a terminal target. Fall back to the first terminal
/// only when no surface has focus.
fn control_terminal_target(
    state: &State,
    workspace_index: usize,
    surface: Option<(u32, String)>,
) -> Option<(serde_json::Value, crate::terminal::TerminalHandle)> {
    let app_state = state.borrow();
    let workspace = &app_state.workspaces[workspace_index];
    let surface = surface.or_else(|| {
        let pane_id = focused_ids_for_workspace(state, &workspace.id).0?;
        let pane_widget = pane::pane_widget_for_workspace(&workspace.id, pane_id)?;
        Some((pane_id, pane::active_tab_in_pane(&pane_widget)?))
    });
    let (surface_id, handle) = match surface {
        Some((pane_id, tab_id)) => pane::terminal_handle_for_surface(
            &pane::pane_widget_for_workspace(&workspace.id, pane_id)?,
            Some(&tab_id),
        )?,
        None => pane::terminal_handle_for_root(&workspace.root)?,
    };
    Some((
        serde_json::json!({
            "workspace_id": workspace.id.as_str(),
            "workspace_ref": workspace_ref(&workspace.id),
            "surface_id": surface_id.as_str(),
            "surface_ref": surface_ref(&surface_id),
        }),
        handle,
    ))
}

/// Input for a terminal that is still not running must fail: nothing would
/// deliver it later.
fn terminal_not_started() -> BridgeError {
    BridgeError::conflict("terminal has not started yet")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum PaneCreateDirection {
    Left,
    Right,
    Up,
    Down,
}

impl PaneCreateDirection {
    #[allow(dead_code)]
    pub(crate) fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "up" => Some(Self::Up),
            "down" => Some(Self::Down),
            _ => None,
        }
    }
}

impl From<BridgePaneCreateDirection> for PaneCreateDirection {
    fn from(direction: BridgePaneCreateDirection) -> Self {
        match direction {
            BridgePaneCreateDirection::Left => Self::Left,
            BridgePaneCreateDirection::Right => Self::Right,
            BridgePaneCreateDirection::Up => Self::Up,
            BridgePaneCreateDirection::Down => Self::Down,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PaneCreateSplitPlacement {
    pub(crate) orientation: gtk::Orientation,
    pub(crate) new_pane_first: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum PaneCreateTargetError {
    WorkspaceNotFound,
    InvalidSurfaceId(String),
    InvalidPaneId(u32),
    NoPanes,
}

#[allow(dead_code)]
pub(crate) struct ResolvedPaneCreateTarget {
    pub(crate) workspace_id: String,
    pub(crate) pane_id: u32,
    pub(crate) pane_widget: gtk::Widget,
    pub(crate) placement: PaneCreateSplitPlacement,
}

fn pane_create_split_placement(direction: PaneCreateDirection) -> PaneCreateSplitPlacement {
    match direction {
        PaneCreateDirection::Left => PaneCreateSplitPlacement {
            orientation: gtk::Orientation::Horizontal,
            new_pane_first: true,
        },
        PaneCreateDirection::Right => PaneCreateSplitPlacement {
            orientation: gtk::Orientation::Horizontal,
            new_pane_first: false,
        },
        PaneCreateDirection::Up => PaneCreateSplitPlacement {
            orientation: gtk::Orientation::Vertical,
            new_pane_first: true,
        },
        PaneCreateDirection::Down => PaneCreateSplitPlacement {
            orientation: gtk::Orientation::Vertical,
            new_pane_first: false,
        },
    }
}

fn resolve_pane_create_source_id(
    surface_pane_id: Option<u32>,
    pane_id: Option<u32>,
    focused_pane_id: Option<u32>,
    target_workspace_is_active: bool,
    pane_ids: &[u32],
) -> Result<u32, PaneCreateTargetError> {
    if pane_ids.is_empty() {
        return Err(PaneCreateTargetError::NoPanes);
    }

    if let Some(surface_pane_id) = surface_pane_id {
        return Ok(surface_pane_id);
    }

    if let Some(pane_id) = pane_id {
        if pane_ids.contains(&pane_id) {
            return Ok(pane_id);
        }
        return Err(PaneCreateTargetError::InvalidPaneId(pane_id));
    }

    if target_workspace_is_active {
        if let Some(focused_pane_id) = focused_pane_id {
            if pane_ids.contains(&focused_pane_id) {
                return Ok(focused_pane_id);
            }
        }
    }

    pane_ids
        .first()
        .copied()
        .ok_or(PaneCreateTargetError::NoPanes)
}

fn pane_create_target_error(error: PaneCreateTargetError) -> BridgeError {
    match error {
        PaneCreateTargetError::WorkspaceNotFound => BridgeError::not_found("workspace not found"),
        PaneCreateTargetError::InvalidSurfaceId(_) => BridgeError::not_found("surface not found"),
        PaneCreateTargetError::InvalidPaneId(_) => BridgeError::not_found("pane not found"),
        PaneCreateTargetError::NoPanes => BridgeError::not_found("pane not found"),
    }
}

#[allow(dead_code)]
pub(crate) fn resolve_pane_create_target(
    state: &State,
    target: &WorkspaceTarget,
    surface_id: Option<&str>,
    pane_id: Option<u32>,
    direction: PaneCreateDirection,
) -> Result<ResolvedPaneCreateTarget, PaneCreateTargetError> {
    let (workspace_index, surface) = control_request_target(state, target, surface_id, false)
        .map_err(|error| match error {
            SurfaceTargetError::WorkspaceNotFound => PaneCreateTargetError::WorkspaceNotFound,
            SurfaceTargetError::SurfaceNotFound => {
                PaneCreateTargetError::InvalidSurfaceId(surface_id.unwrap_or_default().to_string())
            }
        })?;
    let (workspace_id, workspace_root, pane_summaries, target_workspace_is_active) = {
        let app_state = state.borrow();
        let workspace = &app_state.workspaces[workspace_index];
        (
            workspace.id.clone(),
            workspace.root.clone(),
            workspace_pane_summaries(workspace),
            workspace_index == app_state.active_idx,
        )
    };
    let pane_ids = pane_summaries
        .iter()
        .map(|summary| summary.pane_id)
        .collect::<Vec<_>>();
    let focused_pane_id = target_workspace_is_active
        .then(|| focused_ids_for_workspace(state, &workspace_id).0)
        .flatten();

    let pane_id = resolve_pane_create_source_id(
        surface.map(|(pane_id, _)| pane_id),
        pane_id,
        focused_pane_id,
        target_workspace_is_active,
        &pane_ids,
    )?;
    // A pane hidden by a zoom is excluded from root visibility queries.
    let pane_widget =
        pane::pane_widget_for_root(&workspace_root, pane_id).ok_or_else(|| match surface_id {
            Some(surface_id) => PaneCreateTargetError::InvalidSurfaceId(surface_id.to_string()),
            None => PaneCreateTargetError::InvalidPaneId(pane_id),
        })?;

    Ok(ResolvedPaneCreateTarget {
        workspace_id,
        pane_id,
        pane_widget,
        placement: pane_create_split_placement(direction),
    })
}

fn pane_list_payload_from_summaries(
    pane_summaries: Vec<pane::PaneSummary>,
    focused_pane_id: Option<u32>,
) -> serde_json::Value {
    let panes = pane_summaries
        .into_iter()
        .enumerate()
        .map(|(index, pane)| {
            let mut row = serde_json::Map::new();
            row.insert(
                "pane_id".to_string(),
                serde_json::Value::String(pane.pane_id.to_string()),
            );
            row.insert(
                "pane_ref".to_string(),
                serde_json::Value::String(pane_ref(pane.pane_id)),
            );
            row.insert("index".to_string(), serde_json::json!(index));
            row.insert(
                "surface_count".to_string(),
                serde_json::json!(pane.surface_count),
            );
            let focused = focused_pane_id == Some(pane.pane_id);
            row.insert("focused".to_string(), serde_json::Value::Bool(focused));
            row.insert("selected".to_string(), serde_json::Value::Bool(focused));
            if let Some(surface_id) = pane.active_surface_id {
                row.insert(
                    "surface_id".to_string(),
                    serde_json::Value::String(surface_id.clone()),
                );
                row.insert(
                    "surface_ref".to_string(),
                    serde_json::Value::String(surface_ref(&surface_id)),
                );
            }
            serde_json::Value::Object(row)
        })
        .collect::<Vec<_>>();
    serde_json::json!({ "panes": panes })
}

fn pane_list_payload(state: &State, workspace: &Workspace) -> serde_json::Value {
    let (focused_pane_id, _) = focused_ids_for_workspace(state, &workspace.id);
    pane_list_payload_from_summaries(workspace_pane_summaries(workspace), focused_pane_id)
}

fn surface_list_payload(
    state: &State,
    workspace: &Workspace,
    pane_filter: Option<u32>,
) -> serde_json::Value {
    let (_, focused_surface_id) = focused_ids_for_workspace(state, &workspace.id);
    let surfaces = workspace_surface_summaries(workspace)
        .into_iter()
        .filter(|surface| pane_filter.is_none_or(|pane_id| surface.pane_id == pane_id))
        .enumerate()
        .map(|(index, surface)| {
            let mut row = serde_json::Map::new();
            row.insert(
                "surface_id".to_string(),
                serde_json::Value::String(surface.surface_id.clone()),
            );
            row.insert(
                "surface_ref".to_string(),
                serde_json::Value::String(surface_ref(&surface.surface_id)),
            );
            row.insert(
                "pane_id".to_string(),
                serde_json::Value::String(surface.pane_id.to_string()),
            );
            row.insert(
                "pane_ref".to_string(),
                serde_json::Value::String(pane_ref(surface.pane_id)),
            );
            row.insert("index".to_string(), serde_json::json!(index));
            row.insert(
                "title".to_string(),
                serde_json::Value::String(surface.title.clone()),
            );
            row.insert(
                "type".to_string(),
                serde_json::Value::String(surface.kind.clone()),
            );
            row.insert(
                "selected".to_string(),
                serde_json::Value::Bool(surface.selected),
            );
            row.insert(
                "focused".to_string(),
                serde_json::Value::Bool(
                    focused_surface_id.as_deref() == Some(surface.surface_id.as_str()),
                ),
            );
            if let Some(cwd) = surface.cwd.filter(|cwd| !cwd.is_empty()) {
                row.insert("cwd".to_string(), serde_json::Value::String(cwd));
            }
            if let Some(uri) = surface.uri.filter(|uri| !uri.is_empty()) {
                row.insert("uri".to_string(), serde_json::Value::String(uri));
            }
            serde_json::Value::Object(row)
        })
        .collect::<Vec<_>>();
    serde_json::json!({ "surfaces": surfaces })
}

fn surface_health_row(
    workspace: &Workspace,
    focused_surface_id: Option<&str>,
    index: usize,
    surface: pane::SurfaceSummary,
) -> serde_json::Value {
    let mut row = serde_json::Map::new();
    row.insert("index".to_string(), serde_json::json!(index));
    row.insert(
        "id".to_string(),
        serde_json::Value::String(surface.surface_id.clone()),
    );
    row.insert(
        "ref".to_string(),
        serde_json::Value::String(surface_ref(&surface.surface_id)),
    );
    row.insert(
        "surface_id".to_string(),
        serde_json::Value::String(surface.surface_id.clone()),
    );
    row.insert(
        "surface_ref".to_string(),
        serde_json::Value::String(surface_ref(&surface.surface_id)),
    );
    row.insert(
        "pane_id".to_string(),
        serde_json::Value::String(surface.pane_id.to_string()),
    );
    row.insert(
        "pane_ref".to_string(),
        serde_json::Value::String(pane_ref(surface.pane_id)),
    );
    row.insert(
        "type".to_string(),
        serde_json::Value::String(surface.kind.clone()),
    );
    let focused = focused_surface_id == Some(surface.surface_id.as_str());
    row.insert("focused".to_string(), serde_json::Value::Bool(focused));
    row.insert(
        "selected".to_string(),
        serde_json::Value::Bool(surface.selected),
    );
    row.insert("in_window".to_string(), serde_json::Value::Bool(true));
    row.insert("hidden".to_string(), serde_json::Value::Bool(false));

    if surface.kind == "terminal" {
        if let Some((_surface_id, handle)) =
            pane::pane_widget_for_workspace(&workspace.id, surface.pane_id)
                .and_then(|pane| pane::terminal_handle_for_surface(&pane, Some(&surface.tab_id)))
        {
            let health = handle.health();
            row.insert(
                "healthy".to_string(),
                serde_json::Value::Bool(health.realized && !health.process_exited),
            );
            row.insert(
                "realized".to_string(),
                serde_json::Value::Bool(health.realized),
            );
            row.insert(
                "process_exited".to_string(),
                serde_json::Value::Bool(health.process_exited),
            );
            row.insert("columns".to_string(), serde_json::json!(health.columns));
            row.insert("rows".to_string(), serde_json::json!(health.rows));
            row.insert("width_px".to_string(), serde_json::json!(health.width_px));
            row.insert("height_px".to_string(), serde_json::json!(health.height_px));
        } else {
            row.insert("healthy".to_string(), serde_json::Value::Bool(false));
            row.insert("realized".to_string(), serde_json::Value::Bool(false));
            row.insert("process_exited".to_string(), serde_json::Value::Bool(false));
        }
    } else if surface.kind == "browser" {
        match crate::browser_sandbox::status_nonblocking_or_start_without_flush() {
            crate::browser_sandbox::ProbeState::Pending => {
                row.insert("healthy".to_string(), serde_json::Value::Bool(false));
                row.insert("realized".to_string(), serde_json::Value::Bool(false));
                row.insert("process_exited".to_string(), serde_json::Value::Bool(false));
                row.insert("sandboxed".to_string(), serde_json::Value::Bool(false));
            }
            crate::browser_sandbox::ProbeState::Ready(availability) => {
                row.insert(
                    "healthy".to_string(),
                    serde_json::Value::Bool(availability.is_ok()),
                );
                row.insert(
                    "realized".to_string(),
                    serde_json::Value::Bool(availability.is_ok()),
                );
                row.insert("process_exited".to_string(), serde_json::Value::Bool(false));
                row.insert(
                    "sandboxed".to_string(),
                    serde_json::Value::Bool(
                        availability.as_ref().is_ok_and(|status| status.sandboxed),
                    ),
                );
                if let Err(error) = availability {
                    row.insert("error".to_string(), serde_json::Value::String(error));
                }
            }
        }
    } else {
        row.insert("healthy".to_string(), serde_json::Value::Bool(true));
        row.insert("realized".to_string(), serde_json::Value::Bool(true));
        row.insert("process_exited".to_string(), serde_json::Value::Bool(false));
    }

    serde_json::Value::Object(row)
}

fn surface_health_payload(
    state: &State,
    workspace: &Workspace,
    surface: Option<(u32, String)>,
) -> Result<serde_json::Value, BridgeError> {
    let (_, focused_surface_id) = focused_ids_for_workspace(state, &workspace.id);
    let surfaces = pane::surface_summaries_for_root(&workspace.root)
        .into_iter()
        .filter(|summary| {
            surface.as_ref().is_none_or(|(pane_id, tab_id)| {
                summary.pane_id == *pane_id && summary.tab_id == *tab_id
            })
        })
        .enumerate()
        .map(|(index, surface)| {
            surface_health_row(workspace, focused_surface_id.as_deref(), index, surface)
        })
        .collect::<Vec<_>>();

    // A pane hidden by a zoom is excluded from root visibility queries.
    if surface.is_some() && surfaces.is_empty() {
        return Err(BridgeError::not_found("surface not found"));
    }
    Ok(serde_json::json!({ "surfaces": surfaces }))
}

#[derive(Clone)]
struct WorkspaceSeedSource {
    workspace_cwd: Option<String>,
    workspace_folder_path: Option<String>,
}

#[derive(Clone)]
struct TabDragWorkspaceSeed {
    name: String,
    cwd: Option<String>,
    folder_path: Option<String>,
}

pub(crate) type State = Rc<RefCell<AppState>>;
thread_local! {
    static CONTROL_STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}
const PORTAL_DESKTOP_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SETTINGS_INTERFACE: &str = "org.freedesktop.portal.Settings";
const PORTAL_APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const PORTAL_COLOR_SCHEME_KEY: &str = "color-scheme";
const FREEDESKTOP_NOTIFICATIONS_SERVICE: &str = "org.freedesktop.Notifications";
const FREEDESKTOP_NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const FREEDESKTOP_NOTIFICATIONS_INTERFACE: &str = "org.freedesktop.Notifications";
const GNOME_INTERFACE_SCHEMA: &str = "org.gnome.desktop.interface";
const GNOME_COLOR_SCHEME_KEY: &str = "color-scheme";
const DESKTOP_NOTIFICATION_DBUS_TIMEOUT_MS: i32 = 1_000;
const DESKTOP_NOTIFICATION_EXPIRE_TIMEOUT_MS: i32 = 10_000;
const PORTAL_THEME_READ_TIMEOUT_MS: i32 = 500;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PortalColorSchemePreference {
    #[default]
    Unknown,
    Default,
    Dark,
    Light,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DesktopNotificationTarget {
    workspace_id: String,
    pane_id: Option<u32>,
    tab_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DesktopNotificationRoute {
    target: DesktopNotificationTarget,
    activation_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DesktopNotificationRequest {
    summary: String,
    body: String,
    sound: app_config::NotificationSound,
    target: DesktopNotificationTarget,
}

impl PortalColorSchemePreference {
    fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Default),
            1 => Some(Self::Dark),
            2 => Some(Self::Light),
            _ => None,
        }
    }

    fn resolved(self, gnome_prefers_dark: Option<bool>) -> Option<bool> {
        match self {
            Self::Dark => Some(true),
            Self::Light => Some(false),
            Self::Default | Self::Unknown => gnome_prefers_dark,
        }
    }
}

fn begin_window_move_from_widget(
    widget: &impl IsA<gtk::Widget>,
    window: &adw::ApplicationWindow,
    device: &gtk::gdk::Device,
    button: i32,
    x: f64,
    y: f64,
    timestamp: u32,
) {
    let Some((surface_x, surface_y)) = widget.translate_coordinates(window, x, y) else {
        return;
    };
    let Some(surface) = window.surface() else {
        return;
    };
    let Ok(toplevel) = surface.dynamic_cast::<gtk::gdk::Toplevel>() else {
        return;
    };
    toplevel.begin_move(device, button, surface_x, surface_y, timestamp);
}

fn build_workspace_root(
    state: &State,
    shortcuts: &Rc<ResolvedShortcutConfig>,
    ws_id: &str,
    working_directory: Option<&str>,
    autostart_command: &Rc<RefCell<Option<String>>>,
    layout: &LayoutNodeState,
) -> (gtk::Widget, Rc<SplitTreeContainer>) {
    let tree_node = split_tree::build_split_node_from_layout(
        state,
        shortcuts,
        ws_id,
        working_directory,
        autostart_command,
        layout,
    );
    let container = SplitTreeContainer::new_from_tree(state, tree_node);
    let root = container.widget().clone().upcast::<gtk::Widget>();
    (root, container)
}

pub(crate) fn apply_ratio_value(
    paned: &gtk::Paned,
    orientation: gtk::Orientation,
    ratio: f64,
    applying: &Rc<Cell<bool>>,
) -> bool {
    let ratio = layout_state::clamp_split_ratio(ratio);
    let size = crate::split_tree::paned_extent(paned, orientation);
    if size <= 0 {
        return false;
    }
    let clamped = crate::split_tree::clamp_paned_position(
        paned,
        layout_state::split_position_from_ratio(ratio, size),
    );
    applying.set(true);
    if !paned.is_position_set() || paned.position() != clamped {
        paned.set_position(clamped);
    }
    applying.set(false);
    true
}

pub(crate) fn apply_split_ratio_after_layout(
    paned: &gtk::Paned,
    orientation: gtk::Orientation,
    ratio_cell: Rc<RefCell<f64>>,
    applying: Rc<Cell<bool>>,
    last_size: Rc<Cell<i32>>,
) {
    // If the Paned already has a non-zero allocation at install time, apply
    // the live ratio immediately. Otherwise GTK4's first size_allocate updates
    // `max-position` from `G_MAXINT` and triggers the coalesced resize handler
    // without needing a tick callback.
    let initial_size = crate::split_tree::paned_extent(paned, orientation);
    if initial_size > 0
        && crate::split_tree::paned_both_children_visible(paned)
        && apply_ratio_value(paned, orientation, *ratio_cell.borrow(), &applying)
    {
        last_size.set(initial_size);
    }

    // Re-apply the current data model ratio on every map event (workspace switches).
    // Reads from the cell so drag-adjusted ratios are restored correctly.
    paned.connect_map(move |paned| {
        if !crate::split_tree::paned_both_children_visible(paned)
            || crate::split_tree::is_applying_split_ratio(paned)
        {
            return;
        }
        let ratio = *ratio_cell.borrow();
        if apply_ratio_value(paned, orientation, ratio, &applying) {
            let size = crate::split_tree::paned_extent(paned, orientation);
            if size > 0 {
                last_size.set(size);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// CSS
// ---------------------------------------------------------------------------

const HOST_ENTRY_CSS_CLASS: &str = "limux-host-entry";
const WORKSPACE_RENAME_ENTRY_CSS_CLASS: &str = "limux-ws-rename-entry";
const WORKSPACE_RENAME_ENTRY_CSS_CLASSES: [&str; 2] =
    [HOST_ENTRY_CSS_CLASS, WORKSPACE_RENAME_ENTRY_CSS_CLASS];
const SIDEBAR_HANDLE_CSS_CLASS: &str = "limux-sidebar-handle";
const SIDEBAR_HANDLE_CURSOR_NAME: &str = "col-resize";
const SIDEBAR_RESIZE_HANDLE_WIDTH_PX: i32 = 3;

const BASE_CSS: &str = r#"
:root {
    --limux-host-entry-bg: rgba(255, 255, 255, 0.98);
    --limux-host-entry-fg: rgba(15, 23, 42, 0.96);
    --limux-host-entry-border: rgba(15, 23, 42, 0.16);
    --limux-host-entry-border-focus: rgba(0, 145, 255, 0.72);
    --limux-host-entry-placeholder: rgba(15, 23, 42, 0.5);
}
@media (prefers-color-scheme: dark) {
    :root {
        --limux-host-entry-bg: rgba(44, 44, 48, 0.98);
        --limux-host-entry-fg: rgba(255, 255, 255, 0.96);
        --limux-host-entry-border: rgba(255, 255, 255, 0.14);
        --limux-host-entry-border-focus: rgba(0, 145, 255, 0.78);
        --limux-host-entry-placeholder: rgba(255, 255, 255, 0.48);
    }
}
.limux-host-entry {
    background-color: var(--limux-host-entry-bg);
    color: var(--limux-host-entry-fg);
    border: 1px solid var(--limux-host-entry-border);
    border-radius: 6px;
    caret-color: currentColor;
}
.limux-host-entry:focus-within {
    border-color: var(--limux-host-entry-border-focus);
}
.limux-host-entry text {
    background-color: transparent;
    color: var(--limux-host-entry-fg);
}
.limux-host-entry text placeholder {
    color: var(--limux-host-entry-placeholder);
}
.limux-host-entry image {
    color: var(--limux-host-entry-placeholder);
}

/* ---------- Top bar (matches pane header height/typography) ---------- */
.limux-top-bar {
    background-color: @window_bg_color;
    border-bottom: 1px solid alpha(@window_fg_color, 0.08);
    min-height: 30px;
    padding: 0 4px;
}
.limux-top-bar-btn {
    background: none;
    border: none;
    border-radius: 6px;
    padding: 4px;
    min-height: 0;
    min-width: 0;
    margin: 0 1px;
    color: alpha(@window_fg_color, 0.4);
}
.limux-top-bar-btn:hover {
    background: alpha(@window_fg_color, 0.08);
    color: alpha(@window_fg_color, 0.8);
}
.limux-top-bar-close {
    border-radius: 8px;
    margin: 0 2px 0 1px;
}
.limux-top-bar-close:hover {
    background: alpha(#e81123, 0.85);
    color: #ffffff;
}
.limux-indicator-box {
    margin: 0 4px;
}
.limux-indicator-pill {
    background: transparent;
    color: alpha(@window_fg_color, 0.5);
    border: none;
    border-radius: 4px;
    padding: 2px 10px;
    min-height: 0;
    min-width: 0;
    font-size: 12px;
    font-weight: 500;
    transition: all 120ms ease;
}
.limux-indicator-pill:hover {
    background: alpha(@window_fg_color, 0.06);
    color: alpha(@window_fg_color, 0.75);
}
.limux-indicator-pill-active {
    background: alpha(@window_fg_color, 0.1);
    color: @window_fg_color;
    font-weight: 600;
}
.limux-indicator-pill-active:hover {
    background: alpha(@window_fg_color, 0.14);
}
.limux-indicator-pill-unread {
    color: @window_fg_color;
    font-weight: 600;
}
.limux-indicator-unread-dot {
    color: #f59e0b;
    font-size: 7px;
    margin-right: 4px;
}
.limux-indicator-unread-dot-hidden {
    font-size: 7px;
    margin-right: 0;
    min-width: 0;
}

/* ---------- Sidebar ---------- */
.limux-sidebar {
    background-color: @window_bg_color;
    color: @window_fg_color;
    border-right: 1px solid alpha(@window_fg_color, 0.06);
}
.limux-sidebar-header {
    padding: 0 4px;
    min-height: 30px;
}
.limux-sidebar-list {
    background: transparent;
    /* Make the gap above the first row match the visible gap between rows.
       Adwaita's row adds its own vertical padding; give the first row the
       same leading-space by adding an extra margin-top on it. */
}
.limux-sidebar-list row:first-child .limux-sidebar-row-box {
    margin-top: 4px;
}
/* Strip default ListBox row selection styling; we paint the inner row box instead. */
.limux-sidebar-list row,
.limux-sidebar-list row:selected,
.limux-sidebar-list row:selected:hover,
.limux-sidebar-list row:focus,
.limux-sidebar-list row:focus:focus-visible {
    background: transparent;
    box-shadow: none;
    outline: none;
}
.limux-sidebar-row-box {
    padding: 8px 10px 8px 10px;
    border-radius: 8px;
    margin: 1px 6px;
}
.limux-sidebar-list row:hover .limux-sidebar-row-box {
    background: alpha(@window_fg_color, 0.05);
}
.limux-sidebar-list row:selected .limux-sidebar-row-box {
    background: alpha(@window_fg_color, 0.16);
    box-shadow: inset 0 0 0 2px alpha(@window_fg_color, 0.9);
}
.limux-ws-name {
    color: alpha(@window_fg_color, 0.65);
    font-size: 13px;
    font-weight: 500;
}
.limux-sidebar-list row:selected .limux-ws-name {
    color: @window_fg_color;
    font-weight: 600;
}
.limux-ws-star-btn {
    background: transparent;
    color: alpha(@window_fg_color, 0.3);
    border: none;
    border-radius: 4px;
    min-height: 20px;
    min-width: 20px;
    padding: 0;
    font-size: 12px;
    opacity: 0;
    transition: opacity 150ms ease;
}
.limux-sidebar-list row:hover .limux-ws-star-btn,
.limux-sidebar-list row:selected .limux-ws-star-btn {
    opacity: 1;
}
.limux-ws-star-btn:hover {
    color: alpha(@window_fg_color, 0.9);
}
.limux-sidebar-list row:selected .limux-ws-star-btn {
    color: alpha(@window_fg_color, 0.6);
}
.limux-ws-star-btn-active {
    color: @accent_bg_color;
    opacity: 1;
}

/* Workspace row close X — visible on hover/selected */
.limux-ws-close-btn {
    background: transparent;
    color: alpha(@window_fg_color, 0.35);
    border: none;
    border-radius: 4px;
    min-height: 20px;
    min-width: 20px;
    padding: 0;
    margin: 0;
    opacity: 0;
    -gtk-icon-size: 12px;
    transition: opacity 150ms ease;
}
.limux-sidebar-list row:hover .limux-ws-close-btn,
.limux-sidebar-list row:selected .limux-ws-close-btn {
    opacity: 1;
}
.limux-ws-close-btn:hover {
    background: alpha(@window_fg_color, 0.1);
    color: @window_fg_color;
}
.limux-ws-rename-entry {
    min-height: 0;
    padding: 0 4px;
    margin: 0;
}
.limux-notify-dot {
    color: #f59e0b;
    font-size: 8px;
    margin-right: 6px;
}
.limux-notify-dot-hidden {
    color: transparent;
    font-size: 8px;
    margin-right: 6px;
}
.limux-notify-msg {
    color: alpha(@window_fg_color, 0.3);
    font-size: 11px;
}
.limux-notify-msg-unread {
    color: alpha(#f59e0b, 0.9);
    font-size: 11px;
}
.limux-sidebar-row-unread {
    background-color: alpha(#f59e0b, 0.14);
    border-left: 3px solid #f59e0b;
    border-radius: 8px;
    margin-left: 3px;
}
.limux-sidebar-list row:selected .limux-sidebar-row-box.limux-sidebar-row-unread {
    background: alpha(#f59e0b, 0.18);
    border-left: 3px solid #f59e0b;
}
.limux-sidebar-row-unread .limux-ws-name {
    color: @window_fg_color;
    font-weight: 600;
}
.limux-drop-above .limux-sidebar-row-box {
    border-radius: 0;
    box-shadow: 0 -2px 0 0 @accent_bg_color;
}
.limux-drop-below .limux-sidebar-row-box {
    border-radius: 0;
    box-shadow: 0 2px 0 0 @accent_bg_color;
}
.limux-tab-drop-target {
    background-color: alpha(@accent_bg_color, 0.18);
    border-radius: 8px;
}
.limux-sidebar row:drop(active) {
    box-shadow: none;
}
.limux-sidebar-btn {
    background: alpha(@window_fg_color, 0.06);
    color: alpha(@window_fg_color, 0.5);
    border: 1px solid transparent;
    border-radius: 8px;
    padding: 6px 12px;
    min-height: 0;
    font-size: 18px;
    transition: all 200ms ease;
}
.limux-sidebar-btn:hover {
    background: alpha(@window_fg_color, 0.1);
    color: alpha(@window_fg_color, 0.8);
}
.limux-sidebar-btn-trash {
    background: alpha(@error_color, 0.16);
    color: @error_color;
    border: 1px solid alpha(@error_color, 0.4);
}
.limux-sidebar-btn-trash-hover {
    background: alpha(@error_color, 0.26);
    color: @error_color;
    border: 1px solid alpha(@error_color, 0.7);
}
.limux-tab-drag-active {
    background-color: alpha(@accent_bg_color, 0.12);
    border-width: 1px;
    border-style: dashed;
    border-color: alpha(@accent_bg_color, 0.6);
    border-radius: 8px;
}
.limux-sidebar-btn.limux-tab-drop-target {
    background-color: alpha(@accent_bg_color, 0.28);
    border-color: alpha(@accent_bg_color, 0.9);
}
.limux-sidebar-drop-zone {
    border: 1px solid transparent;
    border-radius: 8px;
    transition: background-color 150ms ease, border-color 150ms ease;
}
.limux-sidebar-drop-zone.limux-tab-drag-active {
    background-color: alpha(@accent_bg_color, 0.06);
    border-style: dashed;
    border-color: alpha(@accent_bg_color, 0.45);
}
.limux-sidebar-drop-zone.limux-tab-drop-target {
    background-color: alpha(@accent_bg_color, 0.16);
    border-style: dashed;
    border-color: alpha(@accent_bg_color, 0.85);
}
.limux-sidebar-drop-hint {
    background-color: alpha(@accent_bg_color, 0.1);
    color: @accent_color;
    border: 1px dashed alpha(@accent_bg_color, 0.65);
    border-radius: 8px;
    padding: 6px 10px;
    font-size: 11.5px;
    font-weight: 600;
    transition: background-color 150ms ease, border-color 150ms ease;
}
.limux-sidebar-drop-hint.limux-tab-drop-target {
    background-color: alpha(@accent_bg_color, 0.24);
    border-style: solid;
    border-color: alpha(@accent_bg_color, 0.9);
}
.limux-sidebar-ssh-btn {
    background: transparent;
    color: alpha(@window_fg_color, 0.55);
    border: 1px solid alpha(@window_fg_color, 0.09);
    border-radius: 6px;
    padding: 3px 8px;
    margin: 2px 6px 6px 6px;
    min-height: 0;
    font-size: 11.5px;
    font-weight: 500;
    transition: all 150ms ease;
}
.limux-sidebar-ssh-btn:hover {
    background: alpha(@window_fg_color, 0.07);
    color: alpha(@window_fg_color, 0.9);
    border-color: alpha(@window_fg_color, 0.16);
}
.limux-sidebar-ssh-btn image {
    -gtk-icon-size: 13px;
    opacity: 0.72;
}
.limux-sidebar-ssh-btn:hover image {
    opacity: 1.0;
}
.limux-dialog-secondary-btn {
    padding: 4px 8px;
    min-height: 26px;
    font-size: 12px;
    color: alpha(@window_fg_color, 0.7);
    border: 1px solid alpha(@window_fg_color, 0.12);
    border-radius: 6px;
}
.limux-dialog-secondary-btn:hover {
    background: alpha(@window_fg_color, 0.07);
    color: @window_fg_color;
}
.limux-ws-path {
    color: alpha(@window_fg_color, 0.3);
    font-size: 11px;
}
.limux-sidebar-list row:selected .limux-ws-path {
    color: alpha(@window_fg_color, 0.45);
}
.limux-content {
    background-color: @window_bg_color;
}
.limux-sidebar-handle {
    min-width: 3px;
    background-color: alpha(@window_fg_color, 0.08);
}
.limux-sidebar-handle:hover {
    background-color: alpha(@accent_bg_color, 0.45);
}
"#;

const CONTENT_BACKGROUND_RGB: (u8, u8, u8) = (23, 23, 23);

/// Squares off the CSD window corners and drops the client-side shadow
/// when the compositor draws the window decorations (see
/// `compositor_provides_decorations`), so the window fills the KWin frame
/// without transparent gaps at the corners.
const SSD_CSS: &str = r#"
window.csd,
window.csd:backdrop {
    --window-radius: 0px;
    border-radius: 0;
    box-shadow: none;
    outline: none;
}
"#;

/// True when the compositor speaks the KDE server-decoration protocol
/// (KWin). In that case build_window() requests server-side decorations
/// from the compositor and skips the in-app header bar.
fn compositor_provides_decorations() -> bool {
    gtk::gdk::Display::default()
        .and_then(|display| display.downcast::<gdk4_wayland::WaylandDisplay>().ok())
        .map(|display| display.query_registry("org_kde_kwin_server_decoration_manager"))
        .unwrap_or(false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowControlsVisibility {
    minimize: bool,
    maximize: bool,
    close: bool,
}

/// Resolve which CSD window control buttons should be visible.
///
/// KWin server-side decorations and `WindowControlsSide::Hidden` hide all
/// three buttons. Otherwise we honor `gtk-decoration-layout` (for example,
/// Omarchy sets `button-layout = ':'`, hiding all three automatically on
/// Hyprland, while stock GNOME sets `:close`).
fn resolve_window_controls_visibility(
    compositor_provides_decorations: bool,
    controls_side: app_config::WindowControlsSide,
    decoration_layout: Option<&str>,
) -> WindowControlsVisibility {
    if compositor_provides_decorations || controls_side == app_config::WindowControlsSide::Hidden {
        return WindowControlsVisibility {
            minimize: false,
            maximize: false,
            close: false,
        };
    }

    let Some(layout) = decoration_layout else {
        return WindowControlsVisibility {
            minimize: true,
            maximize: true,
            close: true,
        };
    };
    let mut minimize = false;
    let mut maximize = false;
    let mut close = false;
    for side in layout.split(':') {
        for token in side.split(',') {
            match token.trim() {
                "minimize" => minimize = true,
                "maximize" => maximize = true,
                "close" => close = true,
                _ => {}
            }
        }
    }
    WindowControlsVisibility {
        minimize,
        maximize,
        close,
    }
}

fn current_gtk_decoration_layout(display: &gtk::gdk::Display) -> Option<String> {
    let settings = gtk::Settings::for_display(display);
    settings.gtk_decoration_layout().map(|s| s.to_string())
}

fn app_css(background_opacity: f64, config: &app_config::AppConfig) -> String {
    let ssd_css = if compositor_provides_decorations() {
        SSD_CSS
    } else {
        ""
    };
    let (content_bg_rgb, omarchy_css) =
        if crate::omarchy_theme::is_omarchy_active(config.appearance.ui_theme) {
            let palette = crate::omarchy_theme::load_active_palette();
            let bg_rgb = palette
                .map(|p| (p.background.r, p.background.g, p.background.b))
                .unwrap_or(CONTENT_BACKGROUND_RGB);
            let unread_override = (config.appearance.unread_color
                != app_config::UnreadColor::default())
            .then(|| config.appearance.unread_color.css_color());
            (
                bg_rgb,
                crate::omarchy_theme::build_omarchy_css_with_options(
                    palette.as_ref(),
                    crate::omarchy_theme::OmarchyCssOptions {
                        unread_color_override: unread_override,
                        background_opacity,
                        glassy: crate::omarchy_theme::is_omarchy_glassy(),
                    },
                ),
            )
        } else {
            (CONTENT_BACKGROUND_RGB, String::new())
        };
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        build_window_css_with_bg(background_opacity, content_bg_rgb),
        pane::PANE_CSS,
        crate::terminal::CLIPBOARD_TOAST_CSS,
        keybind_editor::KEYBIND_EDITOR_CSS,
        crate::settings_editor::SETTINGS_CSS,
        crate::settings_editor::ui_scale_css(config),
        ssd_css,
        omarchy_css,
        workspace_color::workspace_color_css(),
        sidebar_groups::workspace_group_css(),
    )
}

fn reload_app_css(state: &State, config: &app_config::AppConfig) {
    let background_opacity =
        sanitize_background_opacity(crate::terminal::ghostty_background_opacity());
    state
        .borrow()
        .css_provider
        .load_from_data(&app_css(background_opacity, config));
}

// ---------------------------------------------------------------------------
// Window construction
// ---------------------------------------------------------------------------

pub fn build_window(app: &adw::Application) {
    let display = gtk::gdk::Display::default().expect("display");
    let gnome_interface_settings = gnome_interface_settings();
    let portal_color_scheme_preference = Rc::new(Cell::new(PortalColorSchemePreference::Unknown));
    let system_prefers_dark = Rc::new(Cell::new(resolve_system_prefers_dark(
        portal_color_scheme_preference.get(),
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

    // Load CSS
    let provider = gtk::CssProvider::new();
    let all_css = app_css(background_opacity, &config.borrow());
    provider.load_from_data(&all_css);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let swatch_provider = gtk::CssProvider::new();
    swatch_provider.load_from_data(workspace_color::SWATCH_BUTTON_CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &swatch_provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
    );

    let style_manager = adw::StyleManager::default();
    apply_appearance(
        &style_manager,
        system_prefers_dark.get(),
        &config.borrow().appearance,
    );

    // Register custom icons — look for icons dir relative to the executable
    let icon_theme = gtk::IconTheme::for_display(&display);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    // Try several possible icon locations
    for path in [
        exe_dir
            .as_ref()
            .map(|d| d.join("../../rust/limux-host-linux/icons")),
        exe_dir.as_ref().map(|d| d.join("../icons")),
        Some(std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/icons"
        ))),
    ]
    .iter()
    .flatten()
    {
        if path.exists() {
            icon_theme.add_search_path(path);
        }
    }

    let title = "Limux";
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(title)
        .default_width(1400)
        .default_height(900)
        .build();
    apply_window_background_class(&window, background_opacity);

    // Workspace indicator pill container (shared between header and state)
    let indicator_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(2)
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .build();
    indicator_box.add_css_class("limux-indicator-box");
    let indicator_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .child(&indicator_box)
        .build();

    let top_bar_new_ws_btn: gtk::Button;
    let top_bar_open_folder_btn: gtk::Button;
    let top_bar_settings_btn: gtk::Button;

    // The top bar itself is a WindowHandle so empty space drags the window,
    // while the sidebar toggle, workspace pills, and action buttons stay clickable.
    let top_bar_content = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .build();
    top_bar_content.add_css_class("limux-top-bar");

    // Sidebar toggle button (leftmost) — Adwaita sidebar icon
    let sidebar_toggle = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-symbolic")
        .action_name("win.toggle-sidebar")
        .focus_on_click(false)
        .build();
    sidebar_toggle.add_css_class("flat");
    sidebar_toggle.add_css_class("limux-top-bar-btn");
    sidebar_toggle.set_valign(gtk::Align::Center);
    top_bar_content.append(&sidebar_toggle);

    // Settings cog — between the dock toggle and the + button.
    let settings_button = gtk::Button::from_icon_name("emblem-system-symbolic");
    settings_button.add_css_class("flat");
    settings_button.add_css_class("limux-top-bar-btn");
    settings_button.set_focus_on_click(false);
    settings_button.set_valign(gtk::Align::Center);
    settings_button.set_tooltip_text(Some("Settings"));
    top_bar_content.append(&settings_button);
    top_bar_settings_btn = settings_button;

    // New workspace button
    let new_ws = gtk::Button::from_icon_name("list-add-symbolic");
    new_ws.add_css_class("flat");
    new_ws.add_css_class("limux-top-bar-btn");
    new_ws.set_focus_on_click(false);
    new_ws.set_valign(gtk::Align::Center);
    new_ws.set_tooltip_text(Some("New workspace"));
    top_bar_content.append(&new_ws);
    top_bar_new_ws_btn = new_ws;

    let open_folder = gtk::Button::from_icon_name("folder-open-symbolic");
    open_folder.add_css_class("flat");
    open_folder.add_css_class("limux-top-bar-btn");
    open_folder.set_focus_on_click(false);
    open_folder.set_valign(gtk::Align::Center);
    open_folder.set_tooltip_text(Some("Open Folder as Workspace"));
    open_folder.update_property(&[gtk::accessible::Property::Label("Open Folder as Workspace")]);
    top_bar_content.append(&open_folder);
    top_bar_open_folder_btn = open_folder;

    // Workspace indicator pills (takes the rest of the space)
    top_bar_content.append(&indicator_scroll);

    // Window controls on the right — plain buttons styled the same as top-bar
    // action buttons so hover shape matches the pane bar exactly. We skip the
    // stock gtk::WindowControls widget because Adwaita forces circular 24px
    // bubbles that are hard to override cleanly.
    let minimize_btn = gtk::Button::from_icon_name("window-minimize-symbolic");
    minimize_btn.add_css_class("flat");
    minimize_btn.add_css_class("limux-top-bar-btn");
    minimize_btn.set_focus_on_click(false);
    minimize_btn.set_valign(gtk::Align::Center);
    minimize_btn.set_tooltip_text(Some("Minimize"));
    top_bar_content.append(&minimize_btn);

    let maximize_btn = gtk::Button::from_icon_name("window-maximize-symbolic");
    maximize_btn.add_css_class("flat");
    maximize_btn.add_css_class("limux-top-bar-btn");
    maximize_btn.set_focus_on_click(false);
    maximize_btn.set_valign(gtk::Align::Center);
    maximize_btn.set_tooltip_text(Some("Maximize"));
    top_bar_content.append(&maximize_btn);

    let close_btn = gtk::Button::from_icon_name("window-close-symbolic");
    close_btn.add_css_class("flat");
    close_btn.add_css_class("limux-top-bar-btn");
    close_btn.add_css_class("limux-top-bar-close");
    close_btn.set_focus_on_click(false);
    close_btn.set_valign(gtk::Align::Center);
    close_btn.set_tooltip_text(Some("Close"));
    top_bar_content.append(&close_btn);

    {
        let w = window.clone();
        minimize_btn.connect_clicked(move |_| w.minimize());
    }
    {
        let w = window.clone();
        maximize_btn.connect_clicked(move |_| {
            if gtk::prelude::GtkWindowExt::is_maximized(&w) {
                w.unmaximize();
            } else {
                w.maximize();
            }
        });
    }
    {
        let w = window.clone();
        close_btn.connect_clicked(move |_| w.close());
    }

    // KWin draws the window controls after we request server decorations below.
    // On compositors like Hyprland/Omarchy, `gtk-decoration-layout` (e.g. ":")
    // or `WindowControlsSide::Hidden` hides CSD window controls automatically.
    let compositor_provides_decorations = compositor_provides_decorations();
    let initial_controls_visibility = resolve_window_controls_visibility(
        compositor_provides_decorations,
        config.borrow().interface.window_controls_side,
        current_gtk_decoration_layout(&display).as_deref(),
    );
    minimize_btn.set_visible(initial_controls_visibility.minimize);
    maximize_btn.set_visible(initial_controls_visibility.maximize);
    close_btn.set_visible(initial_controls_visibility.close);

    let header = gtk::WindowHandle::builder().child(&top_bar_content).build();

    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::None);
    stack.set_hhomogeneous(false);
    stack.set_vhomogeneous(false);
    stack.set_hexpand(true);
    stack.set_vexpand(true);
    stack.add_css_class("limux-content");

    let sidebar_list = gtk::ListBox::new();
    sidebar_list.set_selection_mode(gtk::SelectionMode::Single);
    sidebar_list.add_css_class("limux-sidebar-list");

    let sidebar_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&sidebar_list)
        .build();
    sidebar_scroll.add_css_class("limux-sidebar-drop-zone");

    let sidebar_drop_hint = gtk::Label::builder()
        .label("+ Move to new workspace")
        .halign(gtk::Align::Fill)
        .margin_start(6)
        .margin_end(6)
        .margin_top(2)
        .margin_bottom(2)
        .visible(false)
        .build();
    sidebar_drop_hint.add_css_class("limux-sidebar-drop-hint");

    let sidebar_drop = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
    sidebar_drop.set_preload(true);
    sidebar_scroll.add_controller(sidebar_drop.clone());

    let sidebar_hint_drop = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
    sidebar_hint_drop.set_preload(true);
    sidebar_drop_hint.add_controller(sidebar_hint_drop.clone());

    // Draggable spacer at the top of the sidebar (for window move)
    let sidebar_drag_area = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .height_request(8)
        .build();
    {
        let window = window.clone();
        let drag_area = sidebar_drag_area.clone();
        let drag = gtk::GestureClick::new();
        drag.set_button(1);
        drag.connect_pressed(move |gesture, _, x, y| {
            let Some(device) = gesture.current_event_device() else {
                return;
            };
            let button = gesture.current_button() as i32;
            let timestamp = gesture.current_event_time();
            begin_window_move_from_widget(&drag_area, &window, &device, button, x, y, timestamp);
            gesture.set_state(gtk::EventSequenceState::Claimed);
        });
        sidebar_drag_area.add_controller(drag);
    }

    let new_ws_btn = top_bar_new_ws_btn.clone();

    // Drop target on the button: workspace drags delete, tab drags create a new workspace.
    let btn_drop = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
    btn_drop.set_preload(true);
    new_ws_btn.add_controller(btn_drop.clone());

    // Alternate header for the sidebar, used when the top bar is hidden.
    // Populated by apply_top_bar_mode() — stays empty + invisible otherwise.
    // Wrapped in a WindowHandle so empty space in the header drags the window
    // (same pattern as the regular top bar).
    let sidebar_header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .build();
    sidebar_header.add_css_class("limux-sidebar-header");
    let sidebar_header_handle = gtk::WindowHandle::builder()
        .child(&sidebar_header)
        .visible(false)
        .build();

    let sidebar = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .build();
    sidebar.add_css_class("limux-sidebar");
    sidebar.append(&sidebar_drag_area);
    sidebar.append(&sidebar_header_handle);
    sidebar.append(&sidebar_scroll);
    sidebar.append(&sidebar_drop_hint);
    let ssh_button_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    let ssh_button_icon = gtk::Image::from_icon_name("network-server-symbolic");
    let ssh_button_label = gtk::Label::builder()
        .label("Connect via SSH…")
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .build();
    ssh_button_box.append(&ssh_button_icon);
    ssh_button_box.append(&ssh_button_label);
    let ssh_button = gtk::Button::builder()
        .child(&ssh_button_box)
        .focus_on_click(false)
        .tooltip_text("Open an SSH connection in a new workspace")
        .build();
    ssh_button.add_css_class("flat");
    ssh_button.add_css_class("limux-sidebar-ssh-btn");
    ssh_button.update_property(&[gtk::accessible::Property::Label("Connect via SSH…")]);
    sidebar.append(&ssh_button);

    let (main_split, sidebar_shell, sidebar_handle) = build_sidebar_split(&sidebar, &stack);

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    vbox.append(&header);
    vbox.append(&main_split);
    window.set_content(Some(&vbox));

    let state: State = Rc::new(RefCell::new(AppState {
        app: app.clone(),
        window: window.clone(),
        top_bar: Some(header.clone()),
        top_bar_content: Some(top_bar_content.clone()),
        top_bar_minimize_btn: Some(minimize_btn.clone()),
        top_bar_maximize_btn: Some(maximize_btn.clone()),
        top_bar_close_btn: Some(close_btn.clone()),
        sidebar_toggle: Some(sidebar_toggle),
        top_bar_new_ws_btn_ref: Some(top_bar_new_ws_btn.clone()),
        top_bar_open_folder_btn_ref: Some(top_bar_open_folder_btn.clone()),
        top_bar_settings_btn: Some(top_bar_settings_btn.clone()),
        sidebar_header: sidebar_header.clone(),
        sidebar_header_handle: sidebar_header_handle.clone(),
        sidebar_drag_area: sidebar_drag_area.clone(),
        top_bar_visible: true,
        config,
        css_provider: provider.clone(),
        system_prefers_dark: system_prefers_dark.clone(),
        workspaces: Vec::new(),
        active_idx: 0,
        sidebar: SidebarLayout::default(),
        group_headers: HashMap::new(),
        last_focused_surface: None,
        pending_focus_restore: None,
        last_workspace_id: None,
        current_pane_by_workspace: HashMap::new(),
        last_pane_by_workspace: HashMap::new(),
        shortcuts,
        stack: stack.clone(),
        indicator_box: indicator_box.clone(),
        indicator_scroll,
        sidebar_list: sidebar_list.clone(),
        sidebar_shell: sidebar_shell.clone(),
        sidebar_handle: sidebar_handle.clone(),
        new_ws_btn: new_ws_btn.clone(),
        sidebar_animation: None,
        sidebar_animation_guard: None,
        sidebar_animation_epoch: 0,
        sidebar_expanded_width: SIDEBAR_WIDTH,
        persistence_suspended: false,
        save_queued: false,
        session_save_timer: None,
        session_store: Err("Session storage has not been initialized".to_string()),
        session_save_waiters: Vec::new(),
        session_save_notice: None,
        session_close_dialog_open: false,
        session_close_pending: None,
        close_after_recovery: false,
        workspace_dragging: None,
        group_dragging: None,
        suppress_sidebar_row_selected: false,
        desktop_notification_routes: HashMap::new(),
        desktop_notification_route_order: VecDeque::new(),
        desktop_notification_proxy: None,
        _theme_portal_signal: None,
        _theme_gnome_settings: None,
        _theme_gnome_signal: None,
        omarchy_theme_watcher: None,
        _reload_signal: None,
        _desktop_notification_token_signal: None,
        _desktop_notification_action_signal: None,
        _desktop_notification_closed_signal: None,
        _gtk_decoration_layout_signal: None,
        compositor_provides_decorations,
        control_server: None,
    }));
    CONTROL_STATE.with(|slot| {
        *slot.borrow_mut() = Some(state.clone());
    });

    {
        let state = state.clone();
        ssh_button.connect_clicked(move |_| {
            let state = state.clone();
            let parent = state.borrow().window.clone();
            crate::ssh_dialog::show(&parent, move |target, persistence| {
                connect_ssh_target(&state, target, persistence);
            });
        });
    }

    install_sidebar_resize(&state, &main_split, &sidebar, &sidebar_shell);

    {
        let state = state.clone();
        window.connect_is_active_notify(move |window| {
            if !window.is_active() {
                let rename_entry = state
                    .try_borrow()
                    .ok()
                    .and_then(|s| active_inline_rename_entry_in(&s.sidebar_list));
                if let Some(entry) = rename_entry {
                    let target = state
                        .try_borrow()
                        .ok()
                        .and_then(|s| s.last_focused_surface.clone());
                    if let Ok(mut app_state) = state.try_borrow_mut() {
                        app_state.pending_focus_restore = target;
                    }
                    // Some window backends do not send focus.leave when an
                    // external application takes activation. Commit the edit
                    // explicitly so both backends preserve deactivation
                    // semantics.
                    entry.emit_activate();
                }
                return;
            }
            restore_pending_focus_if_idle(&state, window.upcast_ref());
            let workspace_id = state
                .borrow()
                .active_workspace()
                .map(|workspace| workspace.id.clone());
            if let Some(workspace_id) = workspace_id {
                clear_visible_tab_unread_on_window_focus(&state, &workspace_id);
            }
        });
    }

    {
        let state = state.clone();
        window.connect_focus_widget_notify(move |window| {
            record_last_focused_surface_from_window(&state, window.upcast_ref());
        });
    }

    {
        let state = state.clone();
        let system_prefers_dark = system_prefers_dark.clone();
        style_manager.connect_dark_notify(move |style_manager| {
            sync_ghostty_color_scheme_for_config(
                style_manager,
                system_prefers_dark.get(),
                &state.borrow().config.borrow().appearance,
            );
        });
    }

    let theme_gnome_signal = gnome_interface_settings.as_ref().map(|settings| {
        connect_gnome_appearance_watch(
            settings,
            state.clone(),
            style_manager.clone(),
            system_prefers_dark.clone(),
            portal_color_scheme_preference.clone(),
        )
    });
    {
        let mut s = state.borrow_mut();
        s._theme_gnome_settings = gnome_interface_settings.clone();
        s._theme_gnome_signal = theme_gnome_signal;
    }
    sync_omarchy_theme_watcher(&state);
    {
        let weak_state = Rc::downgrade(&state);
        let style_manager = style_manager.clone();
        let source_id = attach_unix_signal_handler(libc::SIGUSR2, move || {
            let Some(state) = weak_state.upgrade() else {
                return glib::ControlFlow::Break;
            };
            reload_theme_and_terminal_config(&state, &style_manager);
            glib::ControlFlow::Continue
        });
        state.borrow_mut()._reload_signal = source_id;
    }
    {
        let weak_state = Rc::downgrade(&state);
        crate::terminal::set_on_config_reloaded(Some(Rc::new(move || {
            let Some(state) = weak_state.upgrade() else {
                return;
            };
            let (config_snapshot, window) = {
                let s = state.borrow();
                let cfg = s.config.borrow().clone();
                (cfg, s.window.clone())
            };
            let background_opacity =
                sanitize_background_opacity(crate::terminal::ghostty_background_opacity());
            apply_window_background_class(&window, background_opacity);
            reload_app_css(&state, &config_snapshot);
        })));
    }
    {
        let weak_state = Rc::downgrade(&state);
        let gtk_settings = gtk::Settings::for_display(&display);
        let signal_id = gtk_settings.connect_gtk_decoration_layout_notify(move |_| {
            let Some(state) = weak_state.upgrade() else {
                return;
            };
            apply_top_bar_mode(&state);
        });
        state.borrow_mut()._gtk_decoration_layout_signal = Some(signal_id);
    }
    connect_portal_appearance_watch_async(
        gnome_interface_settings.clone(),
        state.clone(),
        style_manager.clone(),
        system_prefers_dark.clone(),
        portal_color_scheme_preference.clone(),
    );
    connect_desktop_notification_watch_async(state.clone());

    apply_shortcuts_to_application(app, &state.borrow().shortcuts);

    {
        let state = state.clone();
        window.connect_fullscreened_notify(move |_| {
            sync_top_bar_visibility(&state);
        });
    }

    // Apply the initial top-bar layout (controls side, sidebar-header mode,
    // pane leading slot) based on the loaded config.
    apply_top_bar_mode(&state);

    register_app_actions(app, &state);
    register_window_actions(&window, &state);
    install_key_capture(&window, &state);

    // Any click anywhere in the window commits an active inline rename,
    // unless the click is inside the rename entry itself.
    {
        let win = window.clone();
        let click_anywhere = gtk::GestureClick::new();
        click_anywhere.set_propagation_phase(gtk::PropagationPhase::Capture);
        click_anywhere.connect_pressed(move |_, _, x, y| {
            if let Some(entry) = active_inline_rename_entry_in(&win) {
                let allocation = entry.allocation();
                commit_inline_rename_for_click(
                    win.translate_coordinates(&entry, x, y),
                    allocation.width(),
                    allocation.height(),
                    || entry.emit_activate(),
                );
            }
        });
        window.add_controller(click_anywhere);
    }

    {
        let state = state.clone();
        sidebar_list.connect_row_selected(move |_, row| {
            if state.borrow().suppress_sidebar_row_selected {
                return;
            }
            // Group headers sit between workspace rows, so a row's index is
            // not a workspace index.
            let idx = row.and_then(|row| {
                state
                    .borrow()
                    .workspaces
                    .iter()
                    .position(|workspace| &workspace.sidebar_row == row)
            });
            if let Some(idx) = idx {
                switch_workspace(&state, idx);
            }
        });
    }

    {
        let state = state.clone();
        sidebar_list.connect_row_activated(move |_, row| {
            let idx = state
                .borrow()
                .workspaces
                .iter()
                .position(|workspace| &workspace.sidebar_row == row);
            if let Some(idx) = idx {
                switch_workspace(&state, idx);
            } else {
                sidebar_groups::activate_header_row(&state, row);
            }
        });
    }

    {
        let state = state.clone();
        new_ws_btn.connect_clicked(move |_| {
            add_workspace_from_gui(&state);
        });
    }

    {
        let state = state.clone();
        top_bar_open_folder_btn.connect_clicked(move |_| {
            show_workspace_path_dialog(&state);
        });
    }

    // Wire top bar settings button — opens the same settings dialog the
    // pane cog used to, parented on whatever widget makes sense.
    {
        let state = state.clone();
        top_bar_settings_btn.connect_clicked(move |_| {
            open_settings_dialog(&state);
        });
    }

    let tab_drag_listener_id = {
        let state = Rc::downgrade(&state);
        let btn = new_ws_btn.downgrade();
        let sidebar_scroll = sidebar_scroll.downgrade();
        let sidebar_drop_hint = sidebar_drop_hint.downgrade();
        pane::on_tab_drag_change(move |dragging| {
            let promotable = dragging
                && state
                    .upgrade()
                    .is_some_and(|state| active_dragged_tab_can_promote(&state));
            if let Some(btn) = btn.upgrade() {
                if promotable {
                    btn.add_css_class("limux-tab-drag-active");
                } else {
                    btn.remove_css_class("limux-tab-drag-active");
                    btn.remove_css_class("limux-tab-drop-target");
                }
            }
            if let Some(sidebar_scroll) = sidebar_scroll.upgrade() {
                if promotable {
                    sidebar_scroll.add_css_class("limux-tab-drag-active");
                } else {
                    sidebar_scroll.remove_css_class("limux-tab-drag-active");
                    sidebar_scroll.remove_css_class("limux-tab-drop-target");
                }
            }
            if let Some(sidebar_drop_hint) = sidebar_drop_hint.upgrade() {
                if promotable {
                    sidebar_drop_hint.set_visible(true);
                } else {
                    sidebar_drop_hint.remove_css_class("limux-tab-drop-target");
                    sidebar_drop_hint.set_visible(false);
                }
            }
        })
    };
    window.connect_destroy(move |_| {
        pane::remove_tab_drag_listener(tab_drag_listener_id);
    });

    {
        let state = state.clone();
        let sidebar_scroll = sidebar_scroll.clone();
        let sidebar_list = sidebar_list.clone();
        let sidebar_drop_hint = sidebar_drop_hint.clone();
        sidebar_drop.connect_motion(move |_, x, y| {
            let over_child_row = sidebar_scroll
                .translate_coordinates(&sidebar_list, x, y)
                .is_some_and(|(_, list_y)| sidebar_list.row_at_y(list_y as i32).is_some());
            if !over_child_row && pane::is_tab_dragging() && active_dragged_tab_can_promote(&state)
            {
                sidebar_scroll.add_css_class("limux-tab-drop-target");
                sidebar_drop_hint.add_css_class("limux-tab-drop-target");
                gtk::gdk::DragAction::MOVE
            } else {
                sidebar_scroll.remove_css_class("limux-tab-drop-target");
                sidebar_drop_hint.remove_css_class("limux-tab-drop-target");
                gtk::gdk::DragAction::empty()
            }
        });
    }
    {
        let sidebar_scroll = sidebar_scroll.clone();
        let sidebar_drop_hint = sidebar_drop_hint.clone();
        sidebar_drop.connect_leave(move |_| {
            sidebar_scroll.remove_css_class("limux-tab-drop-target");
            sidebar_drop_hint.remove_css_class("limux-tab-drop-target");
        });
    }
    {
        let state = state.clone();
        let sidebar_scroll = sidebar_scroll.clone();
        let sidebar_list = sidebar_list.clone();
        let sidebar_drop_hint = sidebar_drop_hint.clone();
        sidebar_drop.connect_drop(move |_, value, x, y| {
            sidebar_scroll.remove_css_class("limux-tab-drop-target");
            sidebar_drop_hint.remove_css_class("limux-tab-drop-target");
            let over_child_row = sidebar_scroll
                .translate_coordinates(&sidebar_list, x, y)
                .is_some_and(|(_, list_y)| sidebar_list.row_at_y(list_y as i32).is_some());
            if over_child_row {
                return false;
            }
            let Ok(payload) = value.get::<String>() else {
                return false;
            };
            if payload.starts_with(sidebar_groups::GROUP_DRAG_PREFIX) || !payload.contains(':') {
                return false;
            }
            create_workspace_for_tab(&state, &payload)
        });
    }

    {
        let state = state.clone();
        let sidebar_drop_hint = sidebar_drop_hint.clone();
        sidebar_hint_drop.connect_motion(move |_, _, _| {
            if pane::is_tab_dragging() && active_dragged_tab_can_promote(&state) {
                sidebar_drop_hint.add_css_class("limux-tab-drop-target");
                gtk::gdk::DragAction::MOVE
            } else {
                sidebar_drop_hint.remove_css_class("limux-tab-drop-target");
                gtk::gdk::DragAction::empty()
            }
        });
    }
    {
        let sidebar_drop_hint = sidebar_drop_hint.clone();
        sidebar_hint_drop.connect_leave(move |_| {
            sidebar_drop_hint.remove_css_class("limux-tab-drop-target");
        });
    }
    {
        let state = state.clone();
        let sidebar_scroll = sidebar_scroll.clone();
        let sidebar_drop_hint = sidebar_drop_hint.clone();
        sidebar_hint_drop.connect_drop(move |_, value, _, _| {
            sidebar_scroll.remove_css_class("limux-tab-drop-target");
            sidebar_drop_hint.remove_css_class("limux-tab-drop-target");
            let Ok(payload) = value.get::<String>() else {
                return false;
            };
            if payload.starts_with(sidebar_groups::GROUP_DRAG_PREFIX) || !payload.contains(':') {
                return false;
            }
            create_workspace_for_tab(&state, &payload)
        });
    }

    {
        let state = state.clone();
        let btn = new_ws_btn.clone();
        btn_drop.connect_motion(move |_, _, _| {
            if pane::is_tab_dragging() {
                if active_dragged_tab_can_promote(&state) {
                    btn.add_css_class("limux-tab-drop-target");
                    gtk::gdk::DragAction::MOVE
                } else {
                    btn.remove_css_class("limux-tab-drop-target");
                    gtk::gdk::DragAction::empty()
                }
            } else if state.borrow().workspace_dragging.is_some() {
                btn.add_css_class("limux-sidebar-btn-trash-hover");
                gtk::gdk::DragAction::MOVE
            } else {
                gtk::gdk::DragAction::empty()
            }
        });
    }
    {
        let btn = new_ws_btn.clone();
        btn_drop.connect_leave(move |_| {
            btn.remove_css_class("limux-sidebar-btn-trash-hover");
            btn.remove_css_class("limux-tab-drop-target");
        });
    }
    {
        let state = state.clone();
        let btn = new_ws_btn.clone();
        btn_drop.connect_drop(move |_, value, _, _| {
            set_new_workspace_drop_mode(&btn, false);
            btn.remove_css_class("limux-sidebar-btn-trash-hover");
            btn.remove_css_class("limux-tab-drop-target");
            if let Ok(payload) = value.get::<String>() {
                // Groups are deleted from their menu, and only when empty.
                if payload.starts_with(sidebar_groups::GROUP_DRAG_PREFIX) {
                    return false;
                }
                if payload.contains(':') {
                    return create_workspace_for_tab(&state, &payload);
                }
                close_workspace_from_gui(&state, &payload);
                return true;
            }
            false
        });
    }

    // Save the full session on window close.
    {
        let state = state.clone();
        window.connect_close_request(move |window| {
            if !prepare_session_close(&state) {
                return glib::Propagation::Stop;
            }
            pane::remove_tab_drag_listener(tab_drag_listener_id);
            // Settings left open would keep the application running.
            let windows = window.application().map(|app| app.windows());
            for other in windows.unwrap_or_default() {
                if other.transient_for().as_ref() == Some(window.upcast_ref()) {
                    other.destroy();
                }
            }
            stop_session_saves_for_shutdown(&state);
            if let Some(mut control_server) = state.borrow_mut().control_server.take() {
                control_server.stop();
            }
            if let Some(watcher) = state.borrow_mut().omarchy_theme_watcher.take() {
                watcher.stop();
            }
            if let Some(signal_source) = state.borrow_mut()._reload_signal.take() {
                signal_source.remove();
            }
            if let Some(signal_id) = state.borrow_mut()._gtk_decoration_layout_signal.take() {
                if let Some(display) = gtk::gdk::Display::default() {
                    gtk::Settings::for_display(&display).disconnect(signal_id);
                }
            }
            crate::terminal::set_on_config_reloaded(None);
            let split_containers: Vec<_> = state
                .borrow()
                .workspaces
                .iter()
                .map(|workspace| workspace.split_container.clone())
                .collect();
            for split_container in split_containers {
                split_container.retire_panes();
            }
            CONTROL_STATE.with(|slot| {
                slot.borrow_mut().take();
            });
            glib::Propagation::Proceed
        });
    }

    // Bind the control socket before restoring tabs so spawned terminals and
    // GUI hooks inherit the exact socket path owned by this host instance.
    let control_bind_error = match crate::control_bridge::start(dispatch_control_command) {
        Ok(server) => {
            state.borrow_mut().control_server = Some(server);
            None
        }
        Err(error) => Some(error),
    };

    match crate::session_store::SessionStore::load() {
        Ok((store, loaded)) => {
            state.borrow_mut().session_store = Ok(Some(store));
            apply_loaded_session(&state, loaded);
        }
        Err(error) => {
            eprintln!("limux: failed to open session storage: {error}");
            match crate::session_store::SessionStore::load_for_retry() {
                Ok((store, loaded)) => {
                    // This is the snapshot we actually show, not a new disk
                    // baseline adopted after the user has begun making edits.
                    state.borrow_mut().session_store = Ok(Some(store));
                    apply_loaded_session(&state, loaded);
                }
                Err(retry_error) => {
                    state.borrow_mut().session_store = Err(format!(
                        "{error}. A safe startup snapshot could not be read: {retry_error}"
                    ));
                    // No store, nothing is saved: dedup in memory only.
                    let mut loaded = layout_state::load_session();
                    layout_state::dedup_tab_ids(&mut loaded.state);
                    apply_loaded_session(&state, loaded);
                }
            }
        }
    }

    window.present();

    if let Some(error) = control_bind_error {
        show_runtime_error(
            &state,
            "Control socket unavailable",
            &format!(
                "Limux could not start its control socket ({error}). CLI commands and agent hook notifications will not reach this window."
            ),
        );
    }

    // Realize every restored tab so background agents come back on their own.
    // Without this, a restored session stays dead until its tab is clicked.
    schedule_startup_eager_restore(&state);

    // Ask the compositor for server-side decorations when it supports the
    // KDE server-decoration protocol (see the header-bar decision above).
    // libadwaita marks the window client-decorated, which makes GtkWindow
    // compute decorated=false at realize time; forcing the GDK-level
    // property after present() makes GDK request SERVER mode from KWin via
    // org_kde_kwin_server_decoration.
    if compositor_provides_decorations {
        if let Some(surface) = window.surface() {
            if let Ok(toplevel) = surface.downcast::<gtk::gdk::Toplevel>() {
                toplevel.set_decorated(true);
            }
        }
    }
}

const GTK4_14_HOST_ENTRY_CSS: &str = r#"
.limux-host-entry {
    background-color: alpha(@window_bg_color, 0.98);
    color: alpha(@window_fg_color, 0.96);
    border: 1px solid alpha(@window_fg_color, 0.16);
    border-radius: 6px;
    caret-color: currentColor;
}
.limux-host-entry:focus-within {
    border-color: alpha(@accent_bg_color, 0.75);
}
.limux-host-entry text {
    background-color: transparent;
    color: alpha(@window_fg_color, 0.96);
}
.limux-host-entry text placeholder {
    color: alpha(@window_fg_color, 0.5);
}
.limux-host-entry image {
    color: alpha(@window_fg_color, 0.5);
}
"#;

fn base_css_for_runtime_gtk() -> std::borrow::Cow<'static, str> {
    if (gtk::major_version(), gtk::minor_version()) >= (4, 16) {
        return std::borrow::Cow::Borrowed(BASE_CSS);
    }
    if let Some((_, rest)) = BASE_CSS.split_once("/* ---------- Top bar") {
        std::borrow::Cow::Owned(format!(
            "{GTK4_14_HOST_ENTRY_CSS}\n/* ---------- Top bar{rest}"
        ))
    } else {
        std::borrow::Cow::Borrowed(BASE_CSS)
    }
}

#[cfg(test)]
fn build_window_css(background_opacity: f64) -> String {
    build_window_css_with_bg(background_opacity, CONTENT_BACKGROUND_RGB)
}

fn build_window_css_with_bg(background_opacity: f64, (r, g, b): (u8, u8, u8)) -> String {
    let background_opacity = sanitize_background_opacity(background_opacity);
    let base_css = base_css_for_runtime_gtk();
    format!(
        "{base_css}\n.limux-content {{\n    background-color: rgba({r}, {g}, {b}, {background_opacity:.3});\n}}\n"
    )
}

fn build_sidebar_split(sidebar: &gtk::Box, stack: &gtk::Stack) -> (gtk::Box, gtk::Box, gtk::Box) {
    let sidebar_shell = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(false)
        .vexpand(true)
        .build();
    sidebar_shell.append(sidebar);
    set_sidebar_width(&sidebar_shell, SIDEBAR_WIDTH);

    let sidebar_handle = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .width_request(SIDEBAR_RESIZE_HANDLE_WIDTH_PX)
        .hexpand(false)
        .vexpand(true)
        .build();
    sidebar_handle.add_css_class(SIDEBAR_HANDLE_CSS_CLASS);
    sidebar_handle.set_cursor_from_name(Some(SIDEBAR_HANDLE_CURSOR_NAME));

    let main_split = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .hexpand(true)
        .vexpand(true)
        .build();
    main_split.append(&sidebar_shell);
    main_split.append(&sidebar_handle);
    main_split.append(stack);

    (main_split, sidebar_shell, sidebar_handle)
}

fn install_sidebar_resize(
    state: &State,
    main_split: &gtk::Box,
    sidebar: &gtk::Box,
    sidebar_shell: &gtk::Box,
) {
    let resizing_sidebar = Rc::new(Cell::new(false));
    let drag_origin = Rc::new(Cell::new(SIDEBAR_WIDTH));
    let drag_min_width = Rc::new(Cell::new(0i32));
    let drag = gtk::GestureDrag::new();

    {
        let drag_origin = drag_origin.clone();
        let drag_min_width = drag_min_width.clone();
        let sidebar = sidebar.clone();
        let sidebar_shell = sidebar_shell.clone();
        let resizing_sidebar = resizing_sidebar.clone();
        drag.connect_drag_begin(move |gesture, x, _| {
            let current_width = sidebar_width(&sidebar_shell);
            let handle_start = current_width as f64;
            let handle_end = handle_start + SIDEBAR_RESIZE_HANDLE_WIDTH_PX as f64;
            if x < handle_start || x > handle_end {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            let min_width = sidebar_min_width(&sidebar);
            drag_min_width.set(min_width);
            resizing_sidebar.set(true);
            drag_origin.set(current_width.max(min_width));
            gesture.set_state(gtk::EventSequenceState::Claimed);
        });
    }

    {
        let drag_origin = drag_origin.clone();
        let drag_min_width = drag_min_width.clone();
        let sidebar_shell = sidebar_shell.clone();
        let resizing_sidebar = resizing_sidebar.clone();
        let state = state.clone();
        drag.connect_drag_update(move |_, offset_x, _| {
            if !resizing_sidebar.get() {
                return;
            }
            let min_width = drag_min_width.get();
            let width = (drag_origin.get() as f64 + offset_x).round() as i32;
            let width = width.max(min_width);
            set_sidebar_width(&sidebar_shell, width);
            state.borrow_mut().sidebar_expanded_width = width;
        });
    }

    {
        let sidebar_shell = sidebar_shell.clone();
        let resizing_sidebar = resizing_sidebar.clone();
        let state = state.clone();
        drag.connect_drag_end(move |_, _, _| {
            if !resizing_sidebar.replace(false) {
                return;
            }
            state.borrow_mut().sidebar_expanded_width = sidebar_width(&sidebar_shell);
            request_session_save(&state);
        });
    }

    main_split.add_controller(drag);
}

fn set_sidebar_width(sidebar_shell: &gtk::Box, width: i32) {
    sidebar_shell.set_width_request(width.max(0));
}

fn set_sidebar_state_widgets(
    sidebar_shell: &gtk::Box,
    sidebar_handle: &gtk::Box,
    width: i32,
    visible: bool,
) {
    set_sidebar_width(sidebar_shell, width);
    sidebar_shell.set_visible(visible);
    sidebar_handle.set_visible(visible);
}

fn sidebar_width(sidebar_shell: &gtk::Box) -> i32 {
    sidebar_shell.width_request().max(0)
}

fn sidebar_min_width(sidebar: &gtk::Box) -> i32 {
    let (minimum, _, _, _) = sidebar.measure(gtk::Orientation::Horizontal, -1);
    minimum.max(1)
}

fn sanitize_background_opacity(background_opacity: f64) -> f64 {
    if background_opacity.is_finite() {
        background_opacity.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn use_opaque_window_background(background_opacity: f64) -> bool {
    sanitize_background_opacity(background_opacity) >= 1.0
}

fn apply_window_background_class(window: &adw::ApplicationWindow, background_opacity: f64) {
    if use_opaque_window_background(background_opacity) {
        window.add_css_class("background");
    } else {
        window.remove_css_class("background");
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

fn register_window_actions(window: &adw::ApplicationWindow, state: &State) {
    let action_defs: Vec<(&'static str, ShortcutCommand)> = {
        let s = state.borrow();
        s.shortcuts
            .shortcuts
            .iter()
            .filter(|shortcut| shortcut.definition.action_name.starts_with("win."))
            .map(|shortcut| {
                (
                    shortcut.definition.action_basename(),
                    shortcut.definition.command,
                )
            })
            .collect()
    };

    for (name, command) in action_defs {
        let action = gtk::gio::SimpleAction::new(name, None);
        let state = state.clone();
        action.connect_activate(move |_, _| {
            dispatch_shortcut_command(&state, command);
        });
        window.add_action(&action);
    }
}

fn register_app_actions(app: &adw::Application, state: &State) {
    let action_defs: Vec<(&'static str, ShortcutCommand)> = {
        let s = state.borrow();
        s.shortcuts
            .shortcuts
            .iter()
            .filter(|shortcut| shortcut.definition.action_name.starts_with("app."))
            .map(|shortcut| {
                (
                    shortcut.definition.action_basename(),
                    shortcut.definition.command,
                )
            })
            .collect()
    };

    for (name, command) in action_defs {
        if app.lookup_action(name).is_some() {
            continue;
        }
        let action = gtk::gio::SimpleAction::new(name, None);
        let state = state.clone();
        action.connect_activate(move |_, _| {
            dispatch_shortcut_command(&state, command);
        });
        app.add_action(&action);
    }
}

/// Intercept keyboard shortcuts in the CAPTURE phase for window-level bindings.
fn install_key_capture(window: &adw::ApplicationWindow, state: &State) {
    let key_controller = gtk::EventControllerKey::new();
    key_controller.set_propagation_phase(gtk::PropagationPhase::Capture);

    let state = state.clone();
    key_controller.connect_key_pressed(move |controller, keyval, keycode, modifier| {
        let matched = {
            let s = state.borrow();
            let group = controller
                .current_event()
                .and_then(|event| event.downcast::<gtk::gdk::KeyEvent>().ok())
                .map(|event| event.layout() as i32);
            shortcut_match_from_key_press(
                &s.shortcuts,
                || controller.widget().map(|widget| widget.display()),
                keyval,
                keycode,
                modifier,
                group,
            )
        }
        .filter(|matched| {
            let window = controller
                .widget()
                .and_then(|widget| widget.downcast::<gtk::Window>().ok());
            if window
                .as_ref()
                .is_some_and(focused_widget_is_listening_for_keybind_capture)
            {
                return false;
            }
            let context = window
                .as_ref()
                .map(|window| focused_editable_capture_context(&state, window))
                .unwrap_or_default();
            !shortcut_blocked_by_editable(matched.command, matched.editable_capture_policy, context)
        })
        .map(|matched| dispatch_shortcut_command(&state, matched.command))
        .unwrap_or(false);

        shortcut_dispatch_propagation(matched)
    });

    window.add_controller(key_controller);
}

fn focused_widget_is_listening_for_keybind_capture(window: &gtk::Window) -> bool {
    let mut widget = gtk::prelude::GtkWindowExt::focus(window);
    while let Some(current) = widget {
        if current.has_css_class(keybind_editor::KEYBIND_EDITOR_LISTENING_CSS) {
            return true;
        }
        widget = current.parent();
    }
    false
}

fn focused_widget_is_editable(window: &gtk::Window) -> bool {
    let mut widget = gtk::prelude::GtkWindowExt::focus(window);
    while let Some(current) = widget {
        if current.is::<gtk::Entry>()
            || current.is::<gtk::SearchEntry>()
            || current.is::<gtk::TextView>()
        {
            return true;
        }
        widget = current.parent();
    }
    false
}

fn focused_editable_capture_context(state: &State, window: &gtk::Window) -> EditableCaptureContext {
    let gtk_editable = focused_widget_is_editable(window);
    match focused_shortcut_target(state) {
        pane::FocusedShortcutTarget::Browser(target) => EditableCaptureContext {
            gtk_editable,
            browser_dom_editable: target.is_page_editable(),
            find_active: target.is_find_active(),
        },
        pane::FocusedShortcutTarget::Terminal(target) => EditableCaptureContext {
            gtk_editable,
            find_active: target.is_find_active(),
            ..EditableCaptureContext::default()
        },
        _ => EditableCaptureContext {
            gtk_editable,
            ..EditableCaptureContext::default()
        },
    }
}

fn shortcut_allowed_while_find_active(command: ShortcutCommand) -> bool {
    matches!(
        command,
        ShortcutCommand::SurfaceFindNext
            | ShortcutCommand::SurfaceFindPrevious
            | ShortcutCommand::SurfaceFindHide
    )
}

fn shortcut_blocked_by_editable(
    command: ShortcutCommand,
    policy: EditableCapturePolicy,
    context: EditableCaptureContext,
) -> bool {
    if policy == EditableCapturePolicy::AlwaysCapture {
        return false;
    }

    if context.find_active && shortcut_allowed_while_find_active(command) {
        return false;
    }

    context.gtk_editable || context.browser_dom_editable
}

fn shortcut_dispatch_propagation(matched: bool) -> glib::Propagation {
    if matched {
        glib::Propagation::Stop
    } else {
        glib::Propagation::Proceed
    }
}

#[cfg(test)]
fn shortcut_command_from_key_event(
    shortcuts: &ResolvedShortcutConfig,
    keyval: gtk::gdk::Key,
    modifier: gtk::gdk::ModifierType,
) -> Option<ShortcutCommand> {
    shortcut_config::NormalizedShortcut::from_gdk_key(keyval, modifier)
        .map(|shortcut| shortcut.to_runtime_combo())
        .and_then(|combo| shortcuts.command_for_runtime_combo(&combo))
}

struct MatchedShortcut {
    command: ShortcutCommand,
    editable_capture_policy: EditableCapturePolicy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EditableCaptureContext {
    gtk_editable: bool,
    browser_dom_editable: bool,
    find_active: bool,
}

fn shortcut_match_from_key_press(
    shortcuts: &ResolvedShortcutConfig,
    display: impl FnOnce() -> Option<gtk::gdk::Display>,
    keyval: gtk::gdk::Key,
    keycode: u32,
    modifier: gtk::gdk::ModifierType,
    group: Option<i32>,
) -> Option<MatchedShortcut> {
    shortcuts
        .find_for_key_press_with_display(display, keyval, keycode, modifier, group)
        .map(|shortcut| MatchedShortcut {
            command: shortcut.definition.command,
            editable_capture_policy: shortcut.definition.editable_capture_policy,
        })
}

fn dispatch_shortcut_command(state: &State, command: ShortcutCommand) -> bool {
    match command {
        ShortcutCommand::NewWorkspace => {
            add_workspace_from_gui(state);
            true
        }
        ShortcutCommand::CloseWorkspace => {
            close_workspace(state);
            true
        }
        ShortcutCommand::QuitApp => {
            quit_app(state);
            true
        }
        ShortcutCommand::NewInstance => spawn_new_instance(state),
        ShortcutCommand::ToggleSidebar => {
            toggle_sidebar(state);
            true
        }
        ShortcutCommand::ToggleTopBar => {
            toggle_top_bar(state);
            true
        }
        ShortcutCommand::ToggleFullscreen => {
            toggle_fullscreen(state);
            true
        }
        ShortcutCommand::NextWorkspace => {
            cycle_workspace(state, 1);
            true
        }
        ShortcutCommand::PrevWorkspace => {
            cycle_workspace(state, -1);
            true
        }
        ShortcutCommand::CycleTabPrev => {
            cycle_focused_pane_tab(state, -1);
            true
        }
        ShortcutCommand::CycleTabNext => {
            cycle_focused_pane_tab(state, 1);
            true
        }
        ShortcutCommand::SplitDown => {
            split_focused_pane(state, gtk::Orientation::Vertical);
            true
        }
        ShortcutCommand::NewTerminal => {
            add_tab_to_focused_pane(state, false);
            true
        }
        ShortcutCommand::SplitRight => {
            split_focused_pane(state, gtk::Orientation::Horizontal);
            true
        }
        ShortcutCommand::CloseFocusedPane => {
            close_focused_pane(state);
            true
        }
        ShortcutCommand::CloseFocusedTab => {
            close_focused_tab(state);
            true
        }
        ShortcutCommand::ToggleFocusedPaneZoom => {
            toggle_focused_pane_zoom(state);
            true
        }
        ShortcutCommand::FocusLeft => {
            focus_pane_in_direction(state, Direction::Left);
            true
        }
        ShortcutCommand::FocusRight => {
            focus_pane_in_direction(state, Direction::Right);
            true
        }
        ShortcutCommand::FocusUp => {
            focus_pane_in_direction(state, Direction::Up);
            true
        }
        ShortcutCommand::FocusDown => {
            focus_pane_in_direction(state, Direction::Down);
            true
        }
        ShortcutCommand::ActivateWorkspace1 => {
            activate_workspace_shortcut(state, 0);
            true
        }
        ShortcutCommand::ActivateWorkspace2 => {
            activate_workspace_shortcut(state, 1);
            true
        }
        ShortcutCommand::ActivateWorkspace3 => {
            activate_workspace_shortcut(state, 2);
            true
        }
        ShortcutCommand::ActivateWorkspace4 => {
            activate_workspace_shortcut(state, 3);
            true
        }
        ShortcutCommand::ActivateWorkspace5 => {
            activate_workspace_shortcut(state, 4);
            true
        }
        ShortcutCommand::ActivateWorkspace6 => {
            activate_workspace_shortcut(state, 5);
            true
        }
        ShortcutCommand::ActivateWorkspace7 => {
            activate_workspace_shortcut(state, 6);
            true
        }
        ShortcutCommand::ActivateWorkspace8 => {
            activate_workspace_shortcut(state, 7);
            true
        }
        ShortcutCommand::ActivateLastWorkspace => {
            activate_last_workspace_shortcut(state);
            true
        }
        ShortcutCommand::RecentWorkspace => {
            switch_to_recent_workspace(state);
            true
        }
        ShortcutCommand::NextUnreadTerminal => {
            cycle_unread_terminal(state, true);
            true
        }
        ShortcutCommand::PrevUnreadTerminal => {
            cycle_unread_terminal(state, false);
            true
        }
        ShortcutCommand::OpenBrowserInSplit
        | ShortcutCommand::BrowserFocusLocation
        | ShortcutCommand::BrowserBack
        | ShortcutCommand::BrowserForward
        | ShortcutCommand::BrowserReload
        | ShortcutCommand::BrowserInspector
        | ShortcutCommand::BrowserConsole => dispatch_browser_command(state, command),
        ShortcutCommand::SurfaceFind
        | ShortcutCommand::SurfaceFindNext
        | ShortcutCommand::SurfaceFindPrevious
        | ShortcutCommand::SurfaceFindHide
        | ShortcutCommand::SurfaceUseSelectionForFind => {
            dispatch_terminal_command(state, command) || dispatch_browser_command(state, command)
        }
        ShortcutCommand::TerminalClearScrollback
        | ShortcutCommand::TerminalCopy
        | ShortcutCommand::TerminalPaste
        | ShortcutCommand::TerminalIncreaseFontSize
        | ShortcutCommand::TerminalDecreaseFontSize
        | ShortcutCommand::TerminalResetFontSize => dispatch_terminal_command(state, command),
    }
}

fn apply_shortcuts_to_application(app: &adw::Application, shortcuts: &ResolvedShortcutConfig) {
    for (action_name, accels) in shortcuts.gtk_accel_entries() {
        let accel_refs: Vec<&str> = accels.iter().map(String::as_str).collect();
        app.set_accels_for_action(action_name, &accel_refs);
    }
}

fn apply_shortcut_config(state: &State, shortcuts: ResolvedShortcutConfig) {
    let (app, panes, shortcuts_rc) = {
        let mut s = state.borrow_mut();
        s.shortcuts = Rc::new(shortcuts);
        (
            s.app.clone(),
            s.workspaces
                .iter()
                .flat_map(|ws| ws.split_container.panes())
                .collect::<Vec<_>>(),
            s.shortcuts.clone(),
        )
    };

    apply_shortcuts_to_application(&app, &shortcuts_rc);
    sync_sidebar_toggle(state);
    for pane_widget in panes {
        pane::refresh_shortcut_tooltips(&pane_widget, &shortcuts_rc);
    }
}

/// Open the Settings dialog from the top bar (the cog used to live on the
/// pane action row).
fn open_settings_dialog(state: &State) {
    let (parent, config, shortcuts) = {
        let s = state.borrow();
        (
            s.window.clone().upcast::<gtk::Widget>(),
            s.config.clone(),
            s.shortcuts.clone(),
        )
    };

    let on_capture: Rc<
        dyn Fn(
            ShortcutId,
            Option<shortcut_config::NormalizedShortcut>,
        ) -> Result<ResolvedShortcutConfig, String>,
    > = {
        let state = state.clone();
        Rc::new(move |id, binding| persist_shortcut_binding(&state, id, binding))
    };

    #[allow(clippy::type_complexity)]
    let on_config_changed: Rc<dyn Fn(&app_config::AppConfig, &app_config::AppConfig)> = {
        let state = state.clone();
        Rc::new(move |previous, updated| {
            handle_config_change(&state, previous, updated);
        })
    };

    settings_editor::present_settings_dialog(
        &parent,
        settings_editor::SettingsEditorInput {
            config,
            shortcuts,
            on_capture,
            on_config_changed,
        },
    );
}

/// Apply a config change (appearance + interface side effects) and persist.
/// On save error, revert the in-memory config and re-apply the previous state.
fn handle_config_change(
    state: &State,
    previous: &app_config::AppConfig,
    updated: &app_config::AppConfig,
) {
    let style_manager = adw::StyleManager::default();
    let system_prefers_dark = state.borrow().system_prefers_dark.get();
    apply_appearance(&style_manager, system_prefers_dark, &updated.appearance);
    if updated.appearance.ui_theme != previous.appearance.ui_theme {
        crate::terminal::reload_config(crate::omarchy_theme::is_omarchy_active(
            updated.appearance.ui_theme,
        ));
        let opacity = sanitize_background_opacity(crate::terminal::ghostty_background_opacity());
        apply_window_background_class(&state.borrow().window, opacity);
        sync_omarchy_theme_watcher(state);
    }
    if updated.appearance.ui_scale != previous.appearance.ui_scale
        || updated.appearance.unread_color != previous.appearance.unread_color
        || updated.appearance.ui_theme != previous.appearance.ui_theme
    {
        reload_app_css(state, updated);
    }
    if updated.appearance.show_workspace_path != previous.appearance.show_workspace_path {
        sync_workspace_path_visibility(state, updated.appearance.show_workspace_path);
    }
    if previous.interface.window_controls_side != updated.interface.window_controls_side
        || previous.interface.show_top_bar != updated.interface.show_top_bar
        || previous.interface.show_workspace_indicators
            != updated.interface.show_workspace_indicators
    {
        apply_top_bar_mode(state);
    }
    if let Err(err) = app_config::save(previous, updated) {
        state.borrow().config.borrow_mut().clone_from(previous);
        apply_appearance(&style_manager, system_prefers_dark, &previous.appearance);
        if updated.appearance.ui_theme != previous.appearance.ui_theme {
            crate::terminal::reload_config(crate::omarchy_theme::is_omarchy_active(
                previous.appearance.ui_theme,
            ));
            let opacity =
                sanitize_background_opacity(crate::terminal::ghostty_background_opacity());
            apply_window_background_class(&state.borrow().window, opacity);
            sync_omarchy_theme_watcher(state);
        }
        if updated.appearance.ui_scale != previous.appearance.ui_scale
            || updated.appearance.unread_color != previous.appearance.unread_color
            || updated.appearance.ui_theme != previous.appearance.ui_theme
        {
            reload_app_css(state, previous);
        }
        if updated.appearance.show_workspace_path != previous.appearance.show_workspace_path {
            sync_workspace_path_visibility(state, previous.appearance.show_workspace_path);
        }
        apply_top_bar_mode(state);

        let detail = format!("Failed to save Limux settings: {err}");
        eprintln!("limux: {detail}");
        show_runtime_error(state, "Failed to save settings", &detail);
        return;
    }
    let font_size_cleared = previous.font_size.is_some() && updated.font_size.is_none();
    if previous.terminal_font != updated.terminal_font || font_size_cleared {
        let reset_zoom =
            previous.terminal_font.size != updated.terminal_font.size || font_size_cleared;
        crate::terminal::apply_terminal_font_config(&updated.terminal_font, reset_zoom);
    }
    if previous.interface.show_tab_activity != updated.interface.show_tab_activity
        || previous.interface.tab_activity_seconds != updated.interface.tab_activity_seconds
    {
        let config = state.borrow().config.clone();
        pane::apply_tab_activity_config(&config);
    }
}

fn persist_shortcut_binding(
    state: &State,
    id: ShortcutId,
    binding: Option<shortcut_config::NormalizedShortcut>,
) -> Result<ResolvedShortcutConfig, String> {
    let updated = {
        let s = state.borrow();
        s.shortcuts
            .with_binding(id, binding)
            .map_err(|err| err.to_string())?
    };

    let Some(path) = shortcut_config::shortcuts_path() else {
        return Err("config directory unavailable".to_string());
    };

    let display = {
        let s = state.borrow();
        s.stack.display()
    };
    let saved = shortcut_config::write_shortcuts(&path, &updated, &[id], Some(&display))
        .map_err(|err| err.to_string())?;

    apply_shortcut_config(state, saved.clone());
    Ok(saved)
}

fn adw_color_scheme_for(scheme: app_config::ColorScheme) -> adw::ColorScheme {
    match scheme {
        app_config::ColorScheme::System => adw::ColorScheme::Default,
        app_config::ColorScheme::Dark => adw::ColorScheme::ForceDark,
        app_config::ColorScheme::Light => adw::ColorScheme::ForceLight,
    }
}

fn gnome_interface_settings() -> Option<gio::Settings> {
    let schema = gio::SettingsSchemaSource::default()?.lookup(GNOME_INTERFACE_SCHEMA, true)?;
    if !schema.has_key(GNOME_COLOR_SCHEME_KEY) {
        return None;
    }

    Some(gio::Settings::new_full(
        &schema,
        None::<&gio::SettingsBackend>,
        None::<&str>,
    ))
}

fn gnome_prefers_dark_from_raw(raw: &str) -> Option<bool> {
    match raw {
        "prefer-dark" => Some(true),
        "default" | "prefer-light" => Some(false),
        _ => None,
    }
}

fn gnome_prefers_dark(settings: &gio::Settings) -> Option<bool> {
    gnome_prefers_dark_from_raw(settings.string(GNOME_COLOR_SCHEME_KEY).as_str())
}

#[cfg(test)]
fn gtk_system_prefers_dark_from_raw(raw: Option<i32>) -> Option<bool> {
    match raw {
        Some(value) if value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_DARK => Some(true),
        Some(value)
            if value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_LIGHT
                || value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_DEFAULT =>
        {
            Some(false)
        }
        Some(value) if value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_UNSUPPORTED => None,
        Some(_) => Some(false),
        None => None,
    }
}

fn resolve_system_prefers_dark(
    portal_color_scheme_preference: PortalColorSchemePreference,
    gnome_interface_settings: Option<&gio::Settings>,
) -> Option<bool> {
    resolved_system_prefers_dark(
        portal_color_scheme_preference,
        gnome_interface_settings.and_then(gnome_prefers_dark),
    )
}

fn resolved_system_prefers_dark(
    portal_color_scheme_preference: PortalColorSchemePreference,
    gnome_prefers_dark: Option<bool>,
) -> Option<bool> {
    portal_color_scheme_preference.resolved(gnome_prefers_dark)
}

fn portal_color_scheme_preference_from_response(
    response: &glib::Variant,
) -> Option<PortalColorSchemePreference> {
    let value = response.try_child_get::<glib::Variant>(0).ok().flatten()?;
    PortalColorSchemePreference::from_raw(value.try_get::<u32>().ok()?)
}

fn portal_setting_changed_preference(
    parameters: &glib::Variant,
) -> Option<PortalColorSchemePreference> {
    let (namespace, key, value) = parameters
        .try_get::<(String, String, glib::Variant)>()
        .ok()?;
    if namespace != PORTAL_APPEARANCE_NAMESPACE || key != PORTAL_COLOR_SCHEME_KEY {
        return None;
    }

    PortalColorSchemePreference::from_raw(value.try_get::<u32>().ok()?)
}

fn sync_system_prefers_dark_change(
    state: &State,
    style_manager: &adw::StyleManager,
    system_prefers_dark: &Cell<Option<bool>>,
    updated_preference: Option<bool>,
) {
    if updated_preference == system_prefers_dark.get() {
        return;
    }

    system_prefers_dark.set(updated_preference);
    sync_ghostty_color_scheme_for_config(
        style_manager,
        updated_preference,
        &state.borrow().config.borrow().appearance,
    );
}

fn sync_portal_color_scheme_preference_change(
    state: &State,
    style_manager: &adw::StyleManager,
    system_prefers_dark: &Cell<Option<bool>>,
    portal_color_scheme_preference: &Cell<PortalColorSchemePreference>,
    gnome_interface_settings: Option<&gio::Settings>,
    updated_preference: PortalColorSchemePreference,
) {
    if updated_preference == portal_color_scheme_preference.get() {
        return;
    }

    portal_color_scheme_preference.set(updated_preference);
    let resolved_preference =
        resolve_system_prefers_dark(updated_preference, gnome_interface_settings);
    sync_system_prefers_dark_change(
        state,
        style_manager,
        system_prefers_dark,
        resolved_preference,
    );
}

fn connect_portal_appearance_watch_async(
    gnome_interface_settings: Option<gio::Settings>,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) {
    gio::DBusProxy::for_bus(
        gio::BusType::Session,
        gio::DBusProxyFlags::NONE,
        None::<&gio::DBusInterfaceInfo>,
        PORTAL_DESKTOP_SERVICE,
        PORTAL_DESKTOP_PATH,
        PORTAL_SETTINGS_INTERFACE,
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(proxy) = result else {
                return;
            };

            read_portal_appearance_preference_async(
                &proxy,
                gnome_interface_settings.clone(),
                state.clone(),
                style_manager.clone(),
                system_prefers_dark.clone(),
                portal_color_scheme_preference.clone(),
            );

            let subscription = connect_portal_appearance_watch(
                &proxy,
                gnome_interface_settings.clone(),
                state.clone(),
                style_manager.clone(),
                system_prefers_dark.clone(),
                portal_color_scheme_preference.clone(),
            );
            state.borrow_mut()._theme_portal_signal = subscription;
        },
    );
}

fn read_portal_appearance_preference_async(
    proxy: &gio::DBusProxy,
    gnome_interface_settings: Option<gio::Settings>,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) {
    let params = (PORTAL_APPEARANCE_NAMESPACE, PORTAL_COLOR_SCHEME_KEY).to_variant();
    proxy.call(
        "Read",
        Some(&params),
        gio::DBusCallFlags::NONE,
        PORTAL_THEME_READ_TIMEOUT_MS,
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(response) = result else {
                return;
            };
            let Some(updated_preference) = portal_color_scheme_preference_from_response(&response)
            else {
                return;
            };
            sync_portal_color_scheme_preference_change(
                &state,
                &style_manager,
                system_prefers_dark.as_ref(),
                portal_color_scheme_preference.as_ref(),
                gnome_interface_settings.as_ref(),
                updated_preference,
            );
        },
    );
}

fn connect_portal_appearance_watch(
    proxy: &gio::DBusProxy,
    gnome_interface_settings: Option<gio::Settings>,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) -> Option<gio::SignalSubscription> {
    let connection = proxy.connection();
    Some(connection.subscribe_to_signal(
        Some(PORTAL_DESKTOP_SERVICE),
        Some(PORTAL_SETTINGS_INTERFACE),
        Some("SettingChanged"),
        Some(PORTAL_DESKTOP_PATH),
        Some(PORTAL_APPEARANCE_NAMESPACE),
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some(updated_preference) = portal_setting_changed_preference(signal.parameters)
            else {
                return;
            };

            sync_portal_color_scheme_preference_change(
                &state,
                &style_manager,
                system_prefers_dark.as_ref(),
                portal_color_scheme_preference.as_ref(),
                gnome_interface_settings.as_ref(),
                updated_preference,
            );
        },
    ))
}

fn connect_desktop_notification_watch_async(state: State) {
    gio::DBusProxy::for_bus(
        gio::BusType::Session,
        gio::DBusProxyFlags::NONE,
        None::<&gio::DBusInterfaceInfo>,
        FREEDESKTOP_NOTIFICATIONS_SERVICE,
        FREEDESKTOP_NOTIFICATIONS_PATH,
        FREEDESKTOP_NOTIFICATIONS_INTERFACE,
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(proxy) = result else {
                return;
            };

            let token_subscription =
                connect_desktop_notification_token_watch(&proxy, state.clone());
            let action_subscription =
                connect_desktop_notification_action_watch(&proxy, state.clone());
            let closed_subscription =
                connect_desktop_notification_closed_watch(&proxy, state.clone());
            let mut s = state.borrow_mut();
            s.desktop_notification_proxy = Some(proxy);
            s._desktop_notification_token_signal = token_subscription;
            s._desktop_notification_action_signal = action_subscription;
            s._desktop_notification_closed_signal = closed_subscription;
        },
    );
}

fn desktop_notification_id_from_response(response: &glib::Variant) -> Option<u32> {
    response
        .try_child_get::<u32>(0)
        .ok()
        .flatten()
        .or_else(|| response.try_get::<u32>().ok())
}

fn desktop_notification_action_from_signal(parameters: &glib::Variant) -> Option<(u32, String)> {
    parameters.try_get::<(u32, String)>().ok()
}

fn desktop_notification_activation_token_from_signal(
    parameters: &glib::Variant,
) -> Option<(u32, String)> {
    parameters.try_get::<(u32, String)>().ok()
}

fn desktop_notification_closed_id_from_signal(parameters: &glib::Variant) -> Option<u32> {
    parameters.try_get::<(u32, u32)>().ok().map(|(id, _)| id)
}

fn connect_desktop_notification_token_watch(
    proxy: &gio::DBusProxy,
    state: State,
) -> Option<gio::SignalSubscription> {
    let connection = proxy.connection();
    Some(connection.subscribe_to_signal(
        Some(FREEDESKTOP_NOTIFICATIONS_SERVICE),
        Some(FREEDESKTOP_NOTIFICATIONS_INTERFACE),
        Some("ActivationToken"),
        Some(FREEDESKTOP_NOTIFICATIONS_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some((notification_id, activation_token)) =
                desktop_notification_activation_token_from_signal(signal.parameters)
            else {
                return;
            };

            let mut s = state.borrow_mut();
            if let Some(route) = s.desktop_notification_routes.get_mut(&notification_id) {
                route.activation_token = Some(activation_token);
            }
        },
    ))
}

fn connect_desktop_notification_action_watch(
    proxy: &gio::DBusProxy,
    state: State,
) -> Option<gio::SignalSubscription> {
    let connection = proxy.connection();
    Some(connection.subscribe_to_signal(
        Some(FREEDESKTOP_NOTIFICATIONS_SERVICE),
        Some(FREEDESKTOP_NOTIFICATIONS_INTERFACE),
        Some("ActionInvoked"),
        Some(FREEDESKTOP_NOTIFICATIONS_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some((notification_id, action_key)) =
                desktop_notification_action_from_signal(signal.parameters)
            else {
                return;
            };

            if action_key != "default" {
                return;
            }

            let route = {
                let mut s = state.borrow_mut();
                s.desktop_notification_route_order
                    .retain(|id| *id != notification_id);
                s.desktop_notification_routes.remove(&notification_id)
            };
            let Some(route) = route else {
                return;
            };

            activate_desktop_notification_target(
                &state,
                &route.target,
                route.activation_token.as_deref(),
            );
        },
    ))
}

fn connect_desktop_notification_closed_watch(
    proxy: &gio::DBusProxy,
    state: State,
) -> Option<gio::SignalSubscription> {
    let connection = proxy.connection();
    Some(connection.subscribe_to_signal(
        Some(FREEDESKTOP_NOTIFICATIONS_SERVICE),
        Some(FREEDESKTOP_NOTIFICATIONS_INTERFACE),
        Some("NotificationClosed"),
        Some(FREEDESKTOP_NOTIFICATIONS_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some(notification_id) =
                desktop_notification_closed_id_from_signal(signal.parameters)
            else {
                return;
            };

            let mut s = state.borrow_mut();
            s.desktop_notification_route_order
                .retain(|id| *id != notification_id);
            s.desktop_notification_routes.remove(&notification_id);
        },
    ))
}

fn present_existing_window(window: &adw::ApplicationWindow, activation_token: Option<&str>) {
    if let Some(token) = activation_token.filter(|token| !token.is_empty()) {
        window.set_startup_id(token);
    }
    window.present();
}

fn activate_desktop_notification_target(
    state: &State,
    target: &DesktopNotificationTarget,
    activation_token: Option<&str>,
) {
    let (workspace_idx, row, sidebar_list, window, workspace_changed) = {
        let s = state.borrow();
        let Some((idx, workspace)) = s
            .workspaces
            .iter()
            .enumerate()
            .find(|(_, workspace)| workspace.id == target.workspace_id)
        else {
            return;
        };

        (
            idx,
            workspace.sidebar_row.clone(),
            s.sidebar_list.clone(),
            s.window.clone(),
            idx != s.active_idx,
        )
    };

    present_existing_window(&window, activation_token);
    switch_workspace(state, workspace_idx);
    select_sidebar_row_silently(state, &sidebar_list, &row);

    let state_for_focus = state.clone();
    let target_for_focus = target.clone();
    if workspace_changed {
        glib::idle_add_local_once(move || {
            glib::idle_add_local_once(move || {
                focus_desktop_notification_target(&state_for_focus, &target_for_focus);
            });
        });
    } else {
        glib::idle_add_local_once(move || {
            focus_desktop_notification_target(&state_for_focus, &target_for_focus);
        });
    }
}

fn focus_desktop_notification_target(state: &State, target: &DesktopNotificationTarget) -> bool {
    let workspace = {
        let s = state.borrow();
        s.workspaces
            .iter()
            .find(|workspace| workspace.id == target.workspace_id)
            .map(|workspace| (workspace.root.clone(), workspace.split_container.clone()))
    };

    if let Some(pane_id) = target.pane_id {
        if let Some(pane_widget) = pane::find_pane_widget_by_id(pane_id) {
            if let Some((root, container)) = workspace.as_ref() {
                if !split_tree::is_visible_within_root(&pane_widget, root) {
                    if let Some(tab_id) = target.tab_id.as_deref() {
                        pane::activate_tab_in_pane(&pane_widget, tab_id);
                    }
                    if container.reveal_pane(&pane_widget) {
                        // The tab was activated while a zoom hid its pane,
                        // and a rebuild may still keep it out of the window:
                        // the user was taken to it, so it is read either way.
                        if let Some(tab_id) = target.tab_id.as_deref() {
                            pane::mark_tab_read_in_pane(&pane_widget, tab_id);
                        }
                        return true;
                    }
                }
            }
            if let Some(tab_id) = target.tab_id.as_deref() {
                if pane::activate_tab_in_pane(&pane_widget, tab_id) {
                    return true;
                }
            }

            if pane::focus_active_tab_in_pane(&pane_widget) {
                return true;
            }
        }
    }

    if let Some((root, _)) = workspace {
        focus_workspace_entrypoint(&root);
        return true;
    }

    false
}

fn connect_gnome_appearance_watch(
    settings: &gio::Settings,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) -> glib::SignalHandlerId {
    settings.connect_changed(Some(GNOME_COLOR_SCHEME_KEY), move |settings, _| {
        let updated_preference =
            resolve_system_prefers_dark(portal_color_scheme_preference.get(), Some(settings));
        sync_system_prefers_dark_change(
            &state,
            &style_manager,
            system_prefers_dark.as_ref(),
            updated_preference,
        );
    })
}

fn ghostty_prefers_dark(
    scheme: app_config::ColorScheme,
    system_prefers_dark: Option<bool>,
    fallback_dark: bool,
) -> bool {
    match scheme {
        app_config::ColorScheme::Dark => true,
        app_config::ColorScheme::Light => false,
        app_config::ColorScheme::System => system_prefers_dark.unwrap_or(fallback_dark),
    }
}

fn attach_unix_signal_handler<F>(signum: libc::c_int, callback: F) -> Option<glib::SourceId>
where
    F: FnMut() -> glib::ControlFlow + 'static,
{
    use glib::translate::{FromGlib, IntoGlib};

    extern "C" {
        fn g_unix_signal_add_full(
            priority: libc::c_int,
            signum: libc::c_int,
            handler: unsafe extern "C" fn(glib::ffi::gpointer) -> glib::ffi::gboolean,
            user_data: glib::ffi::gpointer,
            notify: unsafe extern "C" fn(glib::ffi::gpointer),
        ) -> u32;
    }

    unsafe extern "C" fn trampoline<F: FnMut() -> glib::ControlFlow + 'static>(
        user_data: glib::ffi::gpointer,
    ) -> glib::ffi::gboolean {
        let callback = unsafe { &mut *(user_data as *mut F) };
        match callback() {
            glib::ControlFlow::Continue => glib::ffi::GTRUE,
            glib::ControlFlow::Break => glib::ffi::GFALSE,
        }
    }

    unsafe extern "C" fn destroy_notify<F>(user_data: glib::ffi::gpointer) {
        unsafe {
            drop(Box::from_raw(user_data as *mut F));
        }
    }

    let boxed = Box::into_raw(Box::new(callback)) as glib::ffi::gpointer;
    let id = unsafe {
        g_unix_signal_add_full(
            glib::Priority::DEFAULT.into_glib(),
            signum,
            trampoline::<F>,
            boxed,
            destroy_notify::<F>,
        )
    };
    if id == 0 {
        unsafe {
            drop(Box::from_raw(boxed as *mut F));
        }
        return None;
    }
    Some(unsafe { glib::SourceId::from_glib(id) })
}

fn reload_theme_and_terminal_config(state: &State, style_manager: &adw::StyleManager) {
    let (config_snapshot, system_prefers_dark, window) = {
        let s = state.borrow();
        let cfg = s.config.borrow().clone();
        let prefers_dark = s.system_prefers_dark.get();
        (cfg, prefers_dark, s.window.clone())
    };
    let omarchy_active =
        crate::omarchy_theme::is_omarchy_active(config_snapshot.appearance.ui_theme);
    crate::terminal::reload_config(omarchy_active);
    let background_opacity =
        sanitize_background_opacity(crate::terminal::ghostty_background_opacity());
    apply_window_background_class(&window, background_opacity);
    apply_appearance(
        style_manager,
        system_prefers_dark,
        &config_snapshot.appearance,
    );
    reload_app_css(state, &config_snapshot);
    sync_omarchy_theme_watcher(state);
}

fn sync_omarchy_theme_watcher(state: &State) {
    let want_watcher = crate::omarchy_theme::should_watch_omarchy(
        state.borrow().config.borrow().appearance.ui_theme,
    );
    if !want_watcher {
        if let Some(watcher) = state.borrow_mut().omarchy_theme_watcher.take() {
            watcher.stop();
        }
        return;
    }
    if state.borrow().omarchy_theme_watcher.is_some() {
        return;
    }
    let weak_state = Rc::downgrade(state);
    let style_manager = adw::StyleManager::default();
    let watcher = crate::omarchy_theme::OmarchyThemeWatcher::start(move || {
        let Some(state) = weak_state.upgrade() else {
            return;
        };
        let ui_theme = state.borrow().config.borrow().appearance.ui_theme;
        if ui_theme != app_config::UiTheme::Default {
            reload_theme_and_terminal_config(&state, &style_manager);
        }
    });
    state.borrow_mut().omarchy_theme_watcher = Some(watcher);
}

fn effective_system_prefers_dark_for_appearance(
    system_prefers_dark: Option<bool>,
    appearance: &app_config::AppearanceConfig,
) -> Option<bool> {
    if crate::omarchy_theme::is_omarchy_active(appearance.ui_theme) {
        crate::omarchy_theme::load_active_palette()
            .map(|palette| palette.is_dark)
            .or(system_prefers_dark)
    } else {
        system_prefers_dark
    }
}

fn sync_ghostty_color_scheme_for_config(
    style_manager: &adw::StyleManager,
    system_prefers_dark: Option<bool>,
    appearance: &app_config::AppearanceConfig,
) {
    let effective_system_dark =
        effective_system_prefers_dark_for_appearance(system_prefers_dark, appearance);
    let dark = ghostty_prefers_dark(
        appearance.ghostty_color_scheme,
        effective_system_dark,
        style_manager.is_dark(),
    );
    crate::terminal::sync_color_scheme(dark);
}

fn apply_appearance(
    style_manager: &adw::StyleManager,
    system_prefers_dark: Option<bool>,
    appearance: &app_config::AppearanceConfig,
) {
    let effective_scheme = if crate::omarchy_theme::is_omarchy_active(appearance.ui_theme)
        && appearance.color_scheme == app_config::ColorScheme::System
    {
        crate::omarchy_theme::load_active_palette()
            .map(|palette| {
                if palette.is_dark {
                    app_config::ColorScheme::Dark
                } else {
                    app_config::ColorScheme::Light
                }
            })
            .unwrap_or(appearance.color_scheme)
    } else {
        appearance.color_scheme
    };
    style_manager.set_color_scheme(adw_color_scheme_for(effective_scheme));
    sync_ghostty_color_scheme_for_config(style_manager, system_prefers_dark, appearance);
}

/// Detach a widget from its current parent, if it has one. Safe to call
/// regardless of whether the widget is currently parented or not.
fn detach(widget: &impl IsA<gtk::Widget>) {
    let w = widget.as_ref();
    if let Some(parent) = w.parent() {
        if let Some(bx) = parent.downcast_ref::<gtk::Box>() {
            bx.remove(w);
        } else {
            w.unparent();
        }
    }
}

/// Locate the leading pane of the currently active workspace, so we can park
/// the dock toggle there when the top bar is hidden and the sidebar is closed.
fn active_workspace_leading_pane(state: &State) -> Option<gtk::Widget> {
    let root = {
        let s = state.borrow();
        s.active_workspace().map(|ws| ws.root.clone())
    }?;
    Some(first_leaf_pane(&root))
}

/// Reparent the dock toggle, workspace actions, and window controls into the
/// top bar or sidebar header (or park the dock toggle on the active pane when
/// both the top bar and sidebar are hidden).
/// The top-bar widgets resolved from `AppState`, after confirming the optional
/// ones exist. Grouped so the per-layout helpers take a single ref instead of a
/// dozen individual widget arguments.
struct TopBarWidgets {
    handle: gtk::WindowHandle,
    content: gtk::Box,
    dock: gtk::ToggleButton,
    settings: gtk::Button,
    new_ws: gtk::Button,
    open_folder: gtk::Button,
    minimize: gtk::Button,
    maximize: gtk::Button,
    close: gtk::Button,
    indicator_scroll: gtk::ScrolledWindow,
    sidebar_header: gtk::Box,
    sidebar_header_handle: gtk::WindowHandle,
    sidebar_drag_area: gtk::Box,
}

pub(crate) fn apply_top_bar_mode(state: &State) {
    apply_top_bar_mode_impl(state, true);
}

/// Lays out the dock toggle, settings, workspace actions, and window controls
/// in the top bar, sidebar header, or leading pane depending on config and
/// sidebar visibility. `allow_retry` guards a single idle re-run used by the
/// collapsed-sidebar layout when the leading pane is momentarily missing during
/// a workspace rebuild; the retry runs with `false` so it can never loop.
fn apply_top_bar_mode_impl(state: &State, allow_retry: bool) {
    let (
        show_top_bar,
        controls_side,
        controls_visibility,
        show_workspace_indicators,
        sidebar_visible_now,
        widgets,
    ) = {
        let s = state.borrow();
        let config = s.config.borrow();
        let (
            Some(handle),
            Some(content),
            Some(dock),
            Some(settings),
            Some(new_ws),
            Some(open_folder),
            Some(minimize),
            Some(maximize),
            Some(close),
        ) = (
            s.top_bar.clone(),
            s.top_bar_content.clone(),
            s.sidebar_toggle.clone(),
            s.top_bar_settings_btn.clone(),
            s.top_bar_new_ws_btn_ref.clone(),
            s.top_bar_open_folder_btn_ref.clone(),
            s.top_bar_minimize_btn.clone(),
            s.top_bar_maximize_btn.clone(),
            s.top_bar_close_btn.clone(),
        )
        else {
            return;
        };
        let widgets = TopBarWidgets {
            handle,
            content,
            dock,
            settings,
            new_ws,
            open_folder,
            minimize,
            maximize,
            close,
            indicator_scroll: s.indicator_scroll.clone(),
            sidebar_header: s.sidebar_header.clone(),
            sidebar_header_handle: s.sidebar_header_handle.clone(),
            sidebar_drag_area: s.sidebar_drag_area.clone(),
        };
        let decoration_layout = gtk::gdk::Display::default()
            .and_then(|display| current_gtk_decoration_layout(&display));
        let controls_visibility = resolve_window_controls_visibility(
            s.compositor_provides_decorations,
            config.interface.window_controls_side,
            decoration_layout.as_deref(),
        );
        (
            top_bar_should_be_visible(
                config.interface.show_top_bar,
                s.top_bar_visible,
                gtk::prelude::GtkWindowExt::is_fullscreen(&s.window),
            ),
            config.interface.window_controls_side,
            controls_visibility,
            config.interface.show_workspace_indicators,
            // Just the widget's visible property — the paned position can be
            // stale during animations or startup; we don't want to misclassify
            // a set_visible(true) sidebar as closed.
            s.sidebar_shell.get_visible(),
            widgets,
        )
    };

    if widgets.minimize.get_visible() != controls_visibility.minimize {
        widgets.minimize.set_visible(controls_visibility.minimize);
    }
    if widgets.maximize.get_visible() != controls_visibility.maximize {
        widgets.maximize.set_visible(controls_visibility.maximize);
    }
    if widgets.close.get_visible() != controls_visibility.close {
        widgets.close.set_visible(controls_visibility.close);
    }

    {
        let s = state.borrow();
        for ws in &s.workspaces {
            if ws.indicator_button.get_visible() != show_workspace_indicators {
                ws.indicator_button.set_visible(show_workspace_indicators);
            }
        }
    }

    if widgets.handle.get_visible() != show_top_bar {
        widgets.handle.set_visible(show_top_bar);
    }
    let show_sidebar_header = !show_top_bar && sidebar_visible_now;
    if widgets.sidebar_header_handle.get_visible() != show_sidebar_header {
        widgets
            .sidebar_header_handle
            .set_visible(show_sidebar_header);
    }
    let show_sidebar_drag = !show_top_bar && !sidebar_visible_now;
    if widgets.sidebar_drag_area.get_visible() != show_sidebar_drag {
        widgets.sidebar_drag_area.set_visible(show_sidebar_drag);
    }

    // Reparenting unmaps buttons and interrupts an in-flight pointer gesture.
    // Sidebar animation updates must leave an unchanged toolbar in place.
    let toolbar = if show_top_bar {
        Some(&widgets.content)
    } else if sidebar_visible_now {
        Some(&widgets.sidebar_header)
    } else {
        None
    };
    if toolbar.is_some_and(|toolbar| toolbar_layout_matches(toolbar, &widgets, controls_side)) {
        return;
    }
    if !show_top_bar && !sidebar_visible_now {
        let leading_box =
            active_workspace_leading_pane(state).and_then(|pane| pane::pane_leading_box(&pane));
        if let Some(leading) = leading_box {
            if collapsed_dock_layout_matches(&leading, &widgets) {
                return;
            }
        }
    }

    // Detach the mobile widgets from wherever they're parented now — this
    // covers the case where a widget lives in the top bar, the sidebar
    // header, or a pane's leading_box from a previous arrangement.
    detach(&widgets.dock);
    detach(&widgets.settings);
    detach(&widgets.new_ws);
    detach(&widgets.open_folder);
    detach(&widgets.minimize);
    detach(&widgets.maximize);
    detach(&widgets.close);
    detach(&widgets.indicator_scroll);

    // Clear the alt sidebar header from previous arrangements (removes the
    // leftover hexpand spacer child).
    while let Some(child) = widgets.sidebar_header.first_child() {
        widgets.sidebar_header.remove(&child);
    }

    if show_top_bar {
        layout_top_bar_visible(&widgets, controls_side);
        return;
    }

    // Top bar hidden. Hide the whole top-bar widget.
    widgets.handle.set_visible(false);

    if sidebar_visible_now {
        layout_sidebar_header(&widgets, controls_side);
    } else {
        layout_collapsed_dock(state, &widgets, allow_retry);
    }
}

fn collapsed_dock_layout_matches(leading: &gtk::Box, widgets: &TopBarWidgets) -> bool {
    widgets.dock.parent().as_ref() == Some(leading.upcast_ref())
        && widgets.sidebar_header.first_child().is_none()
        && widgets.settings.parent().is_none()
        && widgets.new_ws.parent().is_none()
        && widgets.open_folder.parent().is_none()
        && widgets.minimize.parent().is_none()
        && widgets.maximize.parent().is_none()
        && widgets.close.parent().is_none()
        && widgets.indicator_scroll.parent().is_none()
}

fn toolbar_layout_matches(
    toolbar: &gtk::Box,
    widgets: &TopBarWidgets,
    controls_side: app_config::WindowControlsSide,
) -> bool {
    let first: &gtk::Widget = match controls_side {
        app_config::WindowControlsSide::Left => widgets.close.upcast_ref(),
        app_config::WindowControlsSide::Right | app_config::WindowControlsSide::Hidden => {
            widgets.dock.upcast_ref()
        }
    };
    let parent: &gtk::Widget = toolbar.upcast_ref();
    toolbar.first_child().as_ref() == Some(first)
        && [
            widgets.dock.upcast_ref::<gtk::Widget>(),
            widgets.settings.upcast_ref(),
            widgets.new_ws.upcast_ref(),
            widgets.open_folder.upcast_ref(),
            widgets.minimize.upcast_ref(),
            widgets.maximize.upcast_ref(),
            widgets.close.upcast_ref(),
        ]
        .iter()
        .all(|widget| widget.parent().as_ref() == Some(parent))
}

/// Classic layout: everything back in the top bar, controls at the chosen side.
fn layout_top_bar_visible(w: &TopBarWidgets, controls_side: app_config::WindowControlsSide) {
    // dock | settings | new_ws | open_folder | indicator_box | [controls at side]
    w.content.append(&w.dock);
    w.content.append(&w.settings);
    w.content.append(&w.new_ws);
    w.content.append(&w.open_folder);
    w.content.append(&w.indicator_scroll);

    match controls_side {
        app_config::WindowControlsSide::Left => {
            w.close
                .insert_before(&w.content, w.content.first_child().as_ref());
            w.minimize.insert_after(&w.content, Some(&w.close));
            w.maximize.insert_after(&w.content, Some(&w.minimize));
        }
        app_config::WindowControlsSide::Right | app_config::WindowControlsSide::Hidden => {
            w.content.append(&w.minimize);
            w.content.append(&w.maximize);
            w.content.append(&w.close);
        }
    }

    w.handle.set_visible(true);
    w.sidebar_header_handle.set_visible(false);
    // Top bar already handles window drag — hide the 8px drag strip above
    // the workspace list so the first row sits flush with the sidebar top,
    // matching the sidebar-header mode's spacing.
    w.sidebar_drag_area.set_visible(false);
}

/// Top bar hidden, sidebar open: left group + expanding spacer + right group,
/// so the window controls sit at one end and the app buttons at the other.
fn layout_sidebar_header(w: &TopBarWidgets, controls_side: app_config::WindowControlsSide) {
    let spacer = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .hexpand(true)
        .build();

    match controls_side {
        app_config::WindowControlsSide::Left => {
            // close | min | max || spacer || dock | settings | + | folder
            w.sidebar_header.append(&w.close);
            w.sidebar_header.append(&w.minimize);
            w.sidebar_header.append(&w.maximize);
            w.sidebar_header.append(&spacer);
            w.sidebar_header.append(&w.dock);
            w.sidebar_header.append(&w.settings);
            w.sidebar_header.append(&w.new_ws);
            w.sidebar_header.append(&w.open_folder);
        }
        app_config::WindowControlsSide::Right | app_config::WindowControlsSide::Hidden => {
            // dock | settings | + | folder || spacer || min | max | close
            w.sidebar_header.append(&w.dock);
            w.sidebar_header.append(&w.settings);
            w.sidebar_header.append(&w.new_ws);
            w.sidebar_header.append(&w.open_folder);
            w.sidebar_header.append(&spacer);
            w.sidebar_header.append(&w.minimize);
            w.sidebar_header.append(&w.maximize);
            w.sidebar_header.append(&w.close);
        }
    }
    w.sidebar_header_handle.set_visible(true);
    // Sidebar header replaces the drag strip above it visually, so hide
    // the 8px drag spacer to match the pane header height exactly.
    w.sidebar_drag_area.set_visible(false);
}

/// Top bar hidden, sidebar collapsed: the dock toggle parks on the leading
/// pane, all other controls stay detached. The leading pane can be momentarily
/// absent while the workspace widget tree rebuilds; in that case retry once on
/// idle so the dock toggle doesn't briefly vanish during transient cycles.
fn layout_collapsed_dock(state: &State, w: &TopBarWidgets, allow_retry: bool) {
    w.sidebar_header_handle.set_visible(false);
    w.sidebar_drag_area.set_visible(true);

    let leading_box =
        active_workspace_leading_pane(state).and_then(|pane| pane::pane_leading_box(&pane));
    match leading_box {
        Some(leading) => leading.append(&w.dock),
        None => {
            if allow_retry {
                let state = state.clone();
                glib::idle_add_local_once(move || {
                    apply_top_bar_mode_impl(&state, false);
                });
            } else {
                // With no workspace, there is no pane header to host the toggle.
                w.content.append(&w.dock);
                w.handle.set_visible(true);
            }
        }
    }
}

fn open_keybind_editor_tab(state: &State, pane_widget: &gtk::Widget) {
    let shortcuts = {
        let s = state.borrow();
        s.shortcuts.clone()
    };
    let on_capture: Rc<
        dyn Fn(
            ShortcutId,
            Option<shortcut_config::NormalizedShortcut>,
        ) -> Result<ResolvedShortcutConfig, String>,
    > = {
        let state = state.clone();
        Rc::new(move |id, binding| persist_shortcut_binding(&state, id, binding))
    };
    pane::add_keybind_editor_tab_to_pane(pane_widget, shortcuts, on_capture);
}

fn activate_workspace_shortcut(state: &State, idx: usize) {
    let row_and_list = {
        let s = state.borrow();
        s.workspaces
            .get(idx)
            .map(|ws| (idx, ws.sidebar_row.clone(), s.sidebar_list.clone()))
    };

    if let Some((idx, row, list)) = row_and_list {
        switch_workspace(state, idx);
        select_sidebar_row_silently(state, &list, &row);
    }
}

/// Switch to the workspace the user was in before the current one. Returns
/// its index, or `None` when there is no other recent workspace.
fn switch_to_recent_workspace(state: &State) -> Option<usize> {
    let (index, row, sidebar_list) = {
        let app_state = state.borrow();
        let last_id = app_state.last_workspace_id.as_deref()?;
        let index = app_state
            .workspaces
            .iter()
            .position(|workspace| workspace.id == last_id)?;
        if index == app_state.active_idx {
            return None;
        }
        (
            index,
            app_state.workspaces[index].sidebar_row.clone(),
            app_state.sidebar_list.clone(),
        )
    };
    switch_workspace(state, index);
    select_sidebar_row_silently(state, &sidebar_list, &row);
    Some(index)
}

fn activate_last_workspace_shortcut(state: &State) {
    let last_idx = {
        let s = state.borrow();
        if s.workspaces.is_empty() {
            return;
        }
        s.workspaces.len() - 1
    };
    activate_workspace_shortcut(state, last_idx);
}

// ---------------------------------------------------------------------------
// Workspace indicator pill (top bar)
// ---------------------------------------------------------------------------

fn build_workspace_indicator(name: &str) -> (gtk::Button, gtk::Label) {
    let unread_dot = gtk::Label::builder()
        .label("\u{25CF}")
        .visible(false)
        .build();
    unread_dot.add_css_class("limux-indicator-unread-dot-hidden");

    let label = gtk::Label::builder()
        .label(name)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .max_width_chars(20)
        .build();

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    content.append(&unread_dot);
    content.append(&label);

    let button = gtk::Button::builder()
        .child(&content)
        .focus_on_click(false)
        .build();
    button.add_css_class("flat");
    button.add_css_class("limux-indicator-pill");

    (button, unread_dot)
}

fn sync_indicator_active_state(state: &AppState) {
    for (idx, ws) in state.workspaces.iter().enumerate() {
        let should_be_active = idx == state.active_idx;
        let is_active = ws
            .indicator_button
            .has_css_class("limux-indicator-pill-active");
        if should_be_active && !is_active {
            ws.indicator_button
                .add_css_class("limux-indicator-pill-active");
        } else if !should_be_active && is_active {
            ws.indicator_button
                .remove_css_class("limux-indicator-pill-active");
        }
    }
}

fn update_indicator_label(button: &gtk::Button, name: &str) {
    if let Some(label) = button
        .child()
        .and_then(|content| content.last_child())
        .and_then(|widget| widget.downcast::<gtk::Label>().ok())
    {
        label.set_label(name);
    }
}

// ---------------------------------------------------------------------------
// Sidebar row
// ---------------------------------------------------------------------------

fn build_sidebar_row(
    name: &str,
    folder_path: Option<&str>,
    show_workspace_path: bool,
) -> (
    gtk::ListBoxRow,
    gtk::Label,
    gtk::Button,
    gtk::Label,
    gtk::Label,
    gtk::Label,
    gtk::Button,
) {
    let notify_dot = gtk::Label::builder().label("\u{25CF}").build();
    notify_dot.add_css_class("limux-notify-dot-hidden");

    let name_label = gtk::Label::builder()
        .label(name)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    name_label.add_css_class("limux-ws-name");

    // Close X in the top-right of the row, replaces where the star used to be.
    let close_button = gtk::Button::from_icon_name("window-close-symbolic");
    close_button.add_css_class("flat");
    close_button.add_css_class("limux-ws-close-btn");
    close_button.set_focus_on_click(false);
    close_button.set_valign(gtk::Align::Center);
    close_button.set_halign(gtk::Align::End);
    close_button.set_tooltip_text(Some("Close workspace"));

    let top_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    top_row.append(&notify_dot);
    top_row.append(&name_label);

    let favorite_button = gtk::Button::with_label("\u{2606}");
    favorite_button.add_css_class("flat");
    favorite_button.add_css_class("limux-ws-star-btn");
    favorite_button.set_focus_on_click(false);
    favorite_button.set_valign(gtk::Align::Center);
    favorite_button.set_halign(gtk::Align::End);
    favorite_button.set_tooltip_text(Some("Favorite workspace"));
    top_row.append(&favorite_button);
    top_row.append(&close_button);

    // Second row: the workspace path, when it is enabled and available.
    let path_label = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .margin_start(8)
        .build();
    path_label.add_css_class("limux-ws-path");
    if let Some(p) = folder_path {
        path_label.set_label(&abbreviate_path(p, dirs::home_dir().as_deref()));
        path_label.set_tooltip_text(Some(p));
    } else {
        path_label.set_label("");
    }

    let path_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    path_row.append(&path_label);
    set_workspace_path_row_visibility(&path_label, folder_path, show_workspace_path);

    let notify_label = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .visible(false)
        .margin_start(8)
        .build();
    notify_label.add_css_class("limux-notify-msg");

    let vbox = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .build();
    vbox.add_css_class("limux-sidebar-row-box");
    vbox.append(&top_row);
    vbox.append(&path_row);
    vbox.append(&notify_label);

    let row = gtk::ListBoxRow::new();
    row.set_child(Some(&vbox));

    (
        row,
        name_label,
        favorite_button,
        notify_dot,
        notify_label,
        path_label,
        close_button,
    )
}

fn workspace_path_visible(folder_path: Option<&str>, show_workspace_path: bool) -> bool {
    show_workspace_path && folder_path.is_some()
}

fn set_workspace_path_row_visibility(
    path_label: &gtk::Label,
    folder_path: Option<&str>,
    show_workspace_path: bool,
) {
    let visible = workspace_path_visible(folder_path, show_workspace_path);
    path_label.set_visible(visible);
    if let Some(path_row) = path_label.parent() {
        path_row.set_visible(visible);
    }
}

fn sync_workspace_path_visibility(state: &State, show_workspace_path: bool) {
    let app_state = state.borrow();
    for workspace in &app_state.workspaces {
        set_workspace_path_row_visibility(
            &workspace.path_label,
            workspace.folder_path.as_deref(),
            show_workspace_path,
        );
    }
}

/// Abbreviate a path by replacing the home directory with ~.
fn abbreviate_path(path: &str, home_dir: Option<&Path>) -> String {
    match home_dir.and_then(|home| Path::new(path).strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Workspace management
// ---------------------------------------------------------------------------

#[cfg(test)]
fn workspace_drop_layout_path(layout: &LayoutNodeState) -> Vec<bool> {
    match layout {
        LayoutNodeState::Pane(_) => Vec::new(),
        LayoutNodeState::Split(split) => {
            let mut path = vec![true];
            path.extend(workspace_drop_layout_path(&split.start));
            path
        }
    }
}

fn tab_drag_workspace_seed(
    source: WorkspaceSeedSource,
    title: &str,
    tab_cwd: Option<String>,
) -> TabDragWorkspaceSeed {
    let name = {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            "Workspace".to_string()
        } else {
            trimmed.to_string()
        }
    };
    let cwd = tab_cwd
        .clone()
        .or_else(|| source.workspace_folder_path.clone())
        .or(source.workspace_cwd.clone());
    let folder_path = tab_cwd
        .filter(|cwd| !cwd.trim().is_empty())
        .or(source.workspace_folder_path)
        .filter(|path| !path.trim().is_empty());

    TabDragWorkspaceSeed {
        name,
        cwd,
        folder_path,
    }
}

fn next_active_workspace_index(
    remaining_workspace_ids: &[&str],
    preferred_active_workspace_id: Option<&str>,
    removed_idx: usize,
) -> usize {
    if remaining_workspace_ids.is_empty() {
        return 0;
    }
    if let Some(preferred_id) = preferred_active_workspace_id {
        if let Some(idx) = remaining_workspace_ids
            .iter()
            .position(|workspace_id| *workspace_id == preferred_id)
        {
            return idx;
        }
    }
    removed_idx.min(remaining_workspace_ids.len() - 1)
}

/// A row of palette swatches, optionally led by "No color", with a check on
/// the current colour. The caller wires each button to its colour.
fn build_color_swatches(
    current_color: Option<WorkspaceColor>,
    include_none: bool,
) -> (gtk::Box, Vec<(Option<WorkspaceColor>, gtk::Button)>) {
    let swatch_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    swatch_row.set_margin_top(4);
    swatch_row.set_margin_bottom(4);
    swatch_row.set_halign(gtk::Align::Center);
    // "No color" comes first, then the palette.
    let swatches = include_none
        .then_some(None)
        .into_iter()
        .chain(WorkspaceColor::ALL.into_iter().map(Some))
        .map(|color| {
            // The colour is painted on the label, not the button: see the
            // swatch rules in `workspace_color`.
            let dot = gtk::Label::new(Some(if current_color == color {
                "\u{2713}"
            } else {
                ""
            }));
            dot.add_css_class(workspace_color::SWATCH_CSS_CLASS);
            let swatch = gtk::Button::new();
            swatch.set_child(Some(&dot));
            swatch.add_css_class("flat");
            swatch.add_css_class(workspace_color::SWATCH_BUTTON_CSS_CLASS);
            match color {
                Some(color) => {
                    dot.add_css_class(color.css_class());
                    swatch.set_tooltip_text(Some(color.label()));
                }
                None => {
                    dot.add_css_class(workspace_color::NO_COLOR_SWATCH_CSS_CLASS);
                    swatch.set_tooltip_text(Some("No color"));
                }
            }
            swatch.set_valign(gtk::Align::Center);
            swatch_row.append(&swatch);
            (color, swatch)
        })
        .collect();
    (swatch_row, swatches)
}

/// A popover menu to the right of a sidebar row, not yet shown. Closing it
/// hands the focus back and unparents it.
fn sidebar_menu_popover(state: &State, row: &gtk::ListBoxRow, menu_box: &gtk::Box) -> gtk::Popover {
    let popover = gtk::Popover::new();
    popover.set_child(Some(menu_box));
    popover.set_parent(row);
    popover.set_position(gtk::PositionType::Right);
    // Until the menu has a size, GTK's pointer pick lands on its last button
    // and leaves "Delete" looking hovered. Take pointer input only once laid out.
    menu_box.set_can_target(false);
    menu_box.add_tick_callback(|menu_box, _| {
        if menu_box.width() > 0 {
            menu_box.set_can_target(true);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
    {
        // With the focus still on an item, the unparent would leak the popover
        // (see `terminal::unset_focus_within`); give it back to whatever had it
        // before the menu opened, usually a terminal, never to the row or a
        // widget inside it (Delete may remove the row right after). Failing that,
        // or if it left the window meanwhile, focus the active workspace.
        let previous_focus = row
            .root()
            .and_then(|root| root.focus())
            .filter(|w| w != row.upcast_ref::<gtk::Widget>() && !w.is_ancestor(row))
            .map(|w| w.downgrade());
        let state = state.clone();
        popover.connect_closed(move |p| {
            if crate::terminal::focus_is_within(p.upcast_ref())
                && !previous_focus
                    .as_ref()
                    .and_then(|w| w.upgrade())
                    .is_some_and(|w| w.root().is_some() && w.grab_focus())
            {
                let active_root = state
                    .try_borrow()
                    .ok()
                    .and_then(|s| s.active_workspace().map(|ws| ws.root.clone()));
                if let Some(root) = active_root {
                    focus_workspace_entrypoint(&root);
                }
            }
            if crate::terminal::focus_is_within(p.upcast_ref()) {
                crate::terminal::unset_focus_within(p.upcast_ref());
            }
            p.unparent();
        });
    }

    popover
}

fn show_workspace_context_menu(state: &State, workspace_id: &str, row: &gtk::ListBoxRow) {
    let preferred_pane_id = find_leaf_focused_pane(state)
        .filter(|(id, _)| id == workspace_id)
        .and_then(|(_, pane)| pane::active_surface_summary(&pane).map(|surface| surface.pane_id));
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.set_margin_top(4);
    menu_box.set_margin_bottom(4);
    menu_box.set_margin_start(4);
    menu_box.set_margin_end(4);

    let is_unread = {
        let app_state = state.borrow();
        let workspace_unread = app_state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .is_some_and(|workspace| workspace.unread || workspace.manual_unread);
        workspace_unread || pane::workspace_has_unread_tabs(workspace_id)
    };
    let unread_label = if is_unread {
        "Mark as Read"
    } else {
        "Mark as Unread"
    };
    let unread_btn = gtk::Button::with_label(unread_label);
    unread_btn.add_css_class("flat");
    let new_tab_btn = gtk::Button::with_label("New tab from workspace directory");
    new_tab_btn.add_css_class("flat");
    let rename_btn = gtk::Button::with_label("Rename");
    rename_btn.add_css_class("flat");
    let has_autostart = {
        let app_state = state.borrow();
        app_state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .is_some_and(|workspace| workspace.autostart_command.borrow().is_some())
    };
    let autostart_btn = gtk::Button::with_label(if has_autostart {
        "Edit Autostart…"
    } else {
        "Set Autostart…"
    });
    autostart_btn.add_css_class("flat");
    let delete_btn = gtk::Button::with_label("Delete");
    delete_btn.add_css_class("flat");
    delete_btn.add_css_class("destructive-action");

    menu_box.append(&new_tab_btn);
    menu_box.append(&unread_btn);
    menu_box.append(&rename_btn);
    menu_box.append(&autostart_btn);

    let current_color = {
        let app_state = state.borrow();
        app_state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.color)
    };
    let (swatch_row, swatches) = build_color_swatches(current_color, true);
    menu_box.append(&swatch_row);

    let group_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.append(&group_box);

    menu_box.append(&delete_btn);

    let popover = sidebar_menu_popover(state, row, &menu_box);
    sidebar_groups::append_workspace_group_items(state, workspace_id, &group_box, &popover);

    for (color, button) in swatches {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.downgrade();
        button.connect_clicked(move |_| {
            if let Some(pop) = pop.upgrade() {
                pop.popdown();
            }
            set_workspace_color(&state, &ws_id, color);
        });
    }

    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.downgrade();
        unread_btn.connect_clicked(move |_| {
            if let Some(pop) = pop.upgrade() {
                pop.popdown();
            }
            let state = state.clone();
            let ws_id = ws_id.clone();
            glib::idle_add_local_once(move || {
                let root = {
                    let mut app_state = state.borrow_mut();
                    let Some(workspace) = app_state
                        .workspaces
                        .iter_mut()
                        .find(|workspace| workspace.id == ws_id)
                    else {
                        return;
                    };
                    if is_unread {
                        workspace.unread = false;
                        workspace.manual_unread = false;
                    } else {
                        workspace.manual_unread = true;
                    }
                    workspace.root.clone()
                };
                if is_unread {
                    pane::clear_all_tabs_unread_in_root(&root);
                } else {
                    pane::mark_active_tab_manual_unread_in_root(&root);
                }
                sync_workspace_unread(&state, &ws_id);
                request_session_save(&state);
            });
        });
    }

    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.downgrade();
        new_tab_btn.connect_clicked(move |_| {
            if let Some(pop) = pop.upgrade() {
                pop.popdown();
            }
            let (index, directory, row, sidebar_list, target_pane) = {
                let app_state = state.borrow();
                let Some(index) = app_state
                    .workspaces
                    .iter()
                    .position(|workspace| workspace.id == ws_id)
                else {
                    return;
                };
                let workspace = &app_state.workspaces[index];
                let target_pane = preferred_pane_id
                    .and_then(|id| pane::pane_widget_for_root(&workspace.root, id))
                    .or_else(|| {
                        let first = first_leaf_pane(&workspace.root);
                        pane::active_surface_summary(&first).and_then(|surface| {
                            pane::pane_widget_for_root(&workspace.root, surface.pane_id)
                        })
                    })
                    .or_else(|| {
                        let first = pane::pane_summaries_for_root(&workspace.root)
                            .first()?
                            .pane_id;
                        pane::pane_widget_for_root(&workspace.root, first)
                    });
                let Some(target_pane) = target_pane else {
                    return;
                };
                let directory = workspace
                    .folder_path
                    .clone()
                    .or_else(|| workspace.cwd.borrow().clone());
                (
                    index,
                    directory,
                    workspace.sidebar_row.clone(),
                    app_state.sidebar_list.clone(),
                    target_pane,
                )
            };
            switch_workspace(&state, index);
            select_sidebar_row_silently(&state, &sidebar_list, &row);
            pane::add_terminal_tab_to_pane_in_directory(&target_pane, directory.as_deref());
        });
    }
    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.downgrade();
        rename_btn.connect_clicked(move |_| {
            if let Some(pop) = pop.upgrade() {
                pop.popdown();
            }
            begin_workspace_inline_rename(&state, &ws_id);
        });
    }
    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.downgrade();
        autostart_btn.connect_clicked(move |_| {
            if let Some(pop) = pop.upgrade() {
                pop.popdown();
            }
            show_workspace_autostart_dialog(&state, &ws_id);
        });
    }
    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.downgrade();
        delete_btn.connect_clicked(move |_| {
            if let Some(pop) = pop.upgrade() {
                pop.popdown();
            }
            close_workspace_from_gui(&state, &ws_id);
            request_session_save(&state);
        });
    }
    popover.popup();
}

fn normalize_autostart_command(command: &str) -> Option<String> {
    let command = command.trim();
    (!command.is_empty()).then(|| command.to_string())
}

fn show_workspace_autostart_dialog(state: &State, workspace_id: &str) {
    let (workspace_name, current_command) = {
        let app_state = state.borrow();
        let Some(workspace) = app_state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        let workspace_name = workspace.name.clone();
        let current_command = workspace.autostart_command.borrow().clone();
        (workspace_name, current_command)
    };

    let dialog = gtk::Window::builder()
        .title("Workspace Autostart")
        .modal(true)
        .default_width(520)
        .resizable(false)
        .build();
    if let Some(window) = active_window(state) {
        dialog.set_transient_for(Some(&window));
    }

    let description = gtk::Label::builder()
        .label(format!(
            "Run a command whenever a new terminal opens in {workspace_name}."
        ))
        .halign(gtk::Align::Start)
        .wrap(true)
        .build();
    let entry = gtk::Entry::builder()
        .text(current_command.as_deref().unwrap_or_default())
        .placeholder_text("Command, for example: ssh user@server")
        .hexpand(true)
        .activates_default(true)
        .build();
    let hint = gtk::Label::builder()
        .label("Leave the command empty to disable autostart for this workspace.")
        .halign(gtk::Align::Start)
        .wrap(true)
        .build();
    hint.add_css_class("dim-label");

    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .halign(gtk::Align::End)
        .spacing(8)
        .build();
    let cancel_button = gtk::Button::with_label("Cancel");
    let save_button = gtk::Button::with_label("Save");
    save_button.add_css_class("suggested-action");
    buttons.append(&cancel_button);
    buttons.append(&save_button);

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    content.append(&description);
    content.append(&entry);
    content.append(&hint);
    content.append(&buttons);
    dialog.set_child(Some(&content));
    dialog.set_default_widget(Some(&save_button));

    let dialog_for_cancel = dialog.clone();
    cancel_button.connect_clicked(move |_| dialog_for_cancel.close());

    let dialog_for_key = dialog.clone();
    let key_controller = gtk::EventControllerKey::new();
    key_controller.connect_key_pressed(move |_controller, keyval, _keycode, _modifier| {
        if workspace_autostart_dialog_dismisses(keyval) {
            dialog_for_key.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(key_controller);

    let state_for_save = state.clone();
    let workspace_id_for_save = workspace_id.to_string();
    let dialog_for_save = dialog.clone();
    let entry_for_save = entry.clone();
    save_button.connect_clicked(move |_| {
        let command = normalize_autostart_command(entry_for_save.text().as_str());
        {
            let app_state = state_for_save.borrow();
            let Some(workspace) = app_state
                .workspaces
                .iter()
                .find(|workspace| workspace.id == workspace_id_for_save)
            else {
                dialog_for_save.close();
                return;
            };
            *workspace.autostart_command.borrow_mut() = command;
        }
        request_session_save(&state_for_save);
        dialog_for_save.close();
    });

    let save_button_for_entry = save_button.clone();
    entry.connect_activate(move |_| save_button_for_entry.emit_clicked());
    entry.grab_focus();
    entry.set_position(-1);
    dialog.present();
}

fn workspace_autostart_dialog_dismisses(keyval: gtk::gdk::Key) -> bool {
    keyval == gtk::gdk::Key::Escape
}

fn set_workspace_favorite_visual(workspace: &Workspace, favorite: bool) {
    let symbol = if favorite { "\u{2605}" } else { "\u{2606}" };
    if workspace.favorite_button.label().as_deref() != Some(symbol) {
        workspace.favorite_button.set_label(symbol);
    }
    let is_active = workspace
        .favorite_button
        .has_css_class("limux-ws-star-btn-active");
    if favorite && !is_active {
        workspace
            .favorite_button
            .add_css_class("limux-ws-star-btn-active");
    } else if !favorite && is_active {
        workspace
            .favorite_button
            .remove_css_class("limux-ws-star-btn-active");
    }
}

fn set_workspace_color_visual(workspace: &Workspace) {
    let Some(row_box) = workspace.sidebar_row.child() else {
        return;
    };
    let active_class = workspace.color.map(WorkspaceColor::css_class);
    for color in WorkspaceColor::ALL {
        let class = color.css_class();
        if active_class == Some(class) {
            if !row_box.has_css_class(class) {
                row_box.add_css_class(class);
            }
        } else if row_box.has_css_class(class) {
            row_box.remove_css_class(class);
        }
    }
    let has_colored = row_box.has_css_class(workspace_color::COLORED_ROW_CSS_CLASS);
    match workspace.color {
        Some(_) if !has_colored => row_box.add_css_class(workspace_color::COLORED_ROW_CSS_CLASS),
        None if has_colored => row_box.remove_css_class(workspace_color::COLORED_ROW_CSS_CLASS),
        _ => {}
    }
}

/// Set or clear a workspace's sidebar colour. Returns false for an unknown workspace.
fn set_workspace_color(state: &State, workspace_id: &str, color: Option<WorkspaceColor>) -> bool {
    {
        let mut app_state = state.borrow_mut();
        let Some(workspace) = app_state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
        else {
            return false;
        };
        workspace.color = color;
        set_workspace_color_visual(workspace);
    }
    request_session_save(state);
    true
}

thread_local! {
    static ACTIVE_INLINE_RENAMES: RefCell<Vec<glib::WeakRef<gtk::Entry>>> =
        const { RefCell::new(Vec::new()) };
}

pub(crate) fn register_active_inline_rename(entry: &gtk::Entry) {
    let weak = entry.downgrade();
    ACTIVE_INLINE_RENAMES.with(|slot| {
        let mut entries = slot.borrow_mut();
        entries.retain(|w| {
            w.upgrade()
                .is_some_and(|e| e.parent().is_some() && e != *entry)
        });
        entries.push(weak);
    });
    entry.connect_notify_local(Some("parent"), |entry, _| {
        if entry.parent().is_none() {
            clear_active_inline_rename(entry);
        }
    });
}

fn clear_active_inline_rename(entry: &gtk::Entry) {
    ACTIVE_INLINE_RENAMES.with(|slot| {
        slot.borrow_mut()
            .retain(|w| w.upgrade().is_some_and(|e| e != *entry));
    });
}

pub(crate) fn active_inline_rename_entry_in(
    ancestor: &impl IsA<gtk::Widget>,
) -> Option<gtk::Entry> {
    ACTIVE_INLINE_RENAMES.with(|slot| {
        let mut entries = slot.borrow_mut();
        if entries.is_empty() {
            return None;
        }
        let mut found = None;
        entries.retain(|w| {
            let Some(entry) = w.upgrade() else {
                return false;
            };
            if entry.parent().is_none() {
                return false;
            }
            if found.is_none() && entry.is_ancestor(ancestor) {
                found = Some(entry);
            }
            true
        });
        found
    })
}

/// Find an active rename Entry in the sidebar (if any).
#[cfg(test)]
fn find_active_rename_entry(sidebar_list: &gtk::ListBox) -> Option<gtk::Entry> {
    fn find_entry(widget: &gtk::Widget) -> Option<gtk::Entry> {
        if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
            return Some(entry.clone());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(entry) = find_entry(&c) {
                return Some(entry);
            }
            child = c.next_sibling();
        }
        None
    }
    let mut row = sidebar_list.first_child();
    while let Some(r) = row {
        if let Some(entry) = find_entry(&r) {
            return Some(entry);
        }
        row = r.next_sibling();
    }
    None
}

fn commit_inline_rename_for_click(
    translated_click: Option<(f64, f64)>,
    entry_width: i32,
    entry_height: i32,
    commit: impl FnOnce(),
) {
    let click_is_inside = translated_click.is_some_and(|(x, y)| {
        x >= 0.0 && y >= 0.0 && x <= entry_width as f64 && y <= entry_height as f64
    });
    if !click_is_inside {
        commit();
    }
}

fn begin_workspace_inline_rename(state: &State, workspace_id: &str) {
    let (label, current_name) = {
        let s = state.borrow();
        let Some(workspace) = s
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        (workspace.name_label.clone(), workspace.name.clone())
    };
    let workspace_id = workspace_id.to_string();
    let label_for_commit = label.clone();
    begin_inline_rename(state, &label, &current_name, move |state, next_name| {
        label_for_commit.set_label(&next_name);
        let mut s = state.borrow_mut();
        if let Some(workspace) = s
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
        {
            workspace.name = next_name;
            // Update the indicator pill label
            update_indicator_label(&workspace.indicator_button, &workspace.name);
        }
        drop(s);
        request_session_save(state);
    });
}

/// Swap `label` for an entry holding `current_name`. Enter or a focus loss
/// commits: a non-blank name goes to `on_commit`, then the label returns.
fn begin_inline_rename(
    state: &State,
    label: &gtk::Label,
    current_name: &str,
    on_commit: impl Fn(&State, String) + 'static,
) {
    let Some(parent) = label.parent().and_then(|p| p.downcast::<gtk::Box>().ok()) else {
        return;
    };

    // Avoid stacking multiple rename entries if the user right-clicks repeatedly.
    let mut child = parent.first_child();
    while let Some(widget) = child {
        if widget.is::<gtk::Entry>() {
            return;
        }
        child = widget.next_sibling();
    }

    let restore_target = capture_focus_restore_target(state);
    let entry = gtk::Entry::builder()
        .text(current_name)
        .hexpand(true)
        .build();
    for css_class in WORKSPACE_RENAME_ENTRY_CSS_CLASSES {
        entry.add_css_class(css_class);
    }

    label.set_visible(false);
    parent.insert_child_after(&entry, Some(label));
    register_active_inline_rename(&entry);
    entry.grab_focus();
    entry.select_region(0, -1);

    let commit_guard = Rc::new(std::cell::Cell::new(false));
    let state_for_commit = state.clone();
    let label_for_commit = label.clone();
    let parent_for_commit = parent.clone();
    let on_commit = Rc::new(on_commit);
    let commit = {
        let commit_guard = commit_guard.clone();
        let restore_target = restore_target.clone();
        move |entry: &gtk::Entry, return_focus: bool| {
            if commit_guard.get() {
                return;
            }
            commit_guard.set(true);

            let next_name = entry.text().trim().to_string();
            if !next_name.is_empty() {
                on_commit(&state_for_commit, next_name);
            }

            // Removing a focused entry leaves the target to the caller. After
            // an Enter or a click, return focus unless the click took it. A
            // window deactivation records a deferred restore for reactivation.
            if crate::terminal::focus_is_within(entry.upcast_ref()) {
                let window = entry.root().and_downcast::<gtk::Window>();
                crate::terminal::unset_focus_within(entry.upcast_ref());
                if let Some(window) = window.filter(|_| return_focus) {
                    schedule_focus_restore_if_idle(
                        &state_for_commit,
                        &window,
                        restore_target.clone(),
                    );
                }
            }

            label_for_commit.set_visible(true);
            parent_for_commit.remove(entry);
        }
    };

    {
        let commit = commit.clone();
        entry.connect_activate(move |entry| {
            let return_focus = entry
                .root()
                .and_downcast::<gtk::Window>()
                .is_some_and(|window| window.is_active());
            commit(entry, return_focus);
        });
    }
    {
        let commit = commit.clone();
        let state = state.clone();
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(move |controller| {
            if let Some(widget) = controller.widget() {
                if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
                    let window = entry.root().and_downcast::<gtk::Window>();
                    commit(entry, false);
                    if let Some(window) = window {
                        let state = state.clone();
                        // The controller may leave before the toplevel's
                        // active notification. Decide after GTK processes
                        // both signals whether this was an app deactivation.
                        glib::idle_add_local_once(move || {
                            if !window.is_active() {
                                let target = state
                                    .try_borrow()
                                    .ok()
                                    .and_then(|s| s.last_focused_surface.clone());
                                if let Ok(mut app_state) = state.try_borrow_mut() {
                                    app_state.pending_focus_restore = target;
                                }
                            }
                        });
                    }
                }
            }
        });
        entry.add_controller(focus);
    }
}

fn reorder_workspace_by_id(
    state: &State,
    source_id: &str,
    target_id: &str,
    drop_below: bool,
) -> bool {
    let placement = if drop_below {
        Placement::After
    } else {
        Placement::Before
    };
    let moved = state.borrow_mut().sidebar.move_workspace(
        source_id,
        &RowRef::Workspace(target_id.to_string()),
        placement,
    );
    if moved {
        sidebar_groups::sync_sidebar(state);
        request_session_save(state);
    }
    moved
}

fn toggle_workspace_favorite(state: &State, workspace_id: &str) {
    {
        let mut s = state.borrow_mut();
        let favorite = !s.sidebar.is_favorite(workspace_id);
        if !s.sidebar.set_favorite(workspace_id, favorite) {
            return;
        }
        if let Some(workspace) = s.workspaces.iter().find(|w| w.id == workspace_id) {
            set_workspace_favorite_visual(workspace, favorite);
        }
    }
    sidebar_groups::sync_sidebar(state);
    request_session_save(state);
}

fn handle_tab_drop_to_workspace(state: &State, target_workspace_id: &str, payload: &str) -> bool {
    let Some((pane_id, tab_id)) = payload.split_once(':') else {
        return false;
    };
    let Ok(source_pane_id) = pane_id.parse::<u32>() else {
        return false;
    };
    let Some(source_pane) = pane::find_pane_widget_by_id(source_pane_id) else {
        return false;
    };

    let target_pane = {
        let app_state = state.borrow();
        let Some(workspace) = app_state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == target_workspace_id)
        else {
            return false;
        };
        find_leaf_pane(&workspace.root, gtk::Orientation::Horizontal, true)
    };

    pane::move_tab_to_pane(&source_pane, tab_id, &target_pane)
}

fn set_new_workspace_drop_mode(button: &gtk::Button, deleting: bool) {
    let (icon, label) = if deleting {
        button.add_css_class("limux-sidebar-btn-trash");
        ("user-trash-symbolic", "Delete workspace")
    } else {
        button.remove_css_class("limux-sidebar-btn-trash");
        ("list-add-symbolic", "New workspace")
    };
    button.set_icon_name(icon);
    button.set_tooltip_text(Some(label));
    button.update_property(&[gtk::accessible::Property::Label(label)]);
}

fn can_promote_tab_to_workspace(state: &State, source_pane: &gtk::Widget, tab_id: &str) -> bool {
    if pane::tab_title(source_pane, tab_id).is_none() {
        return false;
    }
    let Some(single_pane_workspace) = ({
        let app_state = state.borrow();
        app_state
            .workspace_for_pane_widget(source_pane)
            .map(|workspace| workspace.split_container.is_single_pane())
    }) else {
        return false;
    };
    !single_pane_workspace || pane::tab_count_in_pane(source_pane) > 1
}

fn active_dragged_tab_can_promote(state: &State) -> bool {
    let Some((pane_id, tab_id)) = pane::active_tab_drag() else {
        return false;
    };
    let Some(source_pane) = pane::find_pane_widget_by_id(pane_id) else {
        return false;
    };
    can_promote_tab_to_workspace(state, &source_pane, &tab_id)
}

fn create_workspace_for_tab(state: &State, payload: &str) -> bool {
    create_workspace_for_tab_in_group(state, payload, None)
}

fn create_workspace_for_tab_in_group(
    state: &State,
    payload: &str,
    target_group_id: Option<&str>,
) -> bool {
    let Some((pane_id, tab_id)) = payload.split_once(':') else {
        return false;
    };
    let Ok(source_pane_id) = pane_id.parse::<u32>() else {
        return false;
    };
    let Some(source_pane) = pane::find_pane_widget_by_id(source_pane_id) else {
        return false;
    };
    promote_tab_to_workspace(state, &source_pane, tab_id, target_group_id)
}

fn promote_tab_to_workspace(
    state: &State,
    source_pane: &gtk::Widget,
    tab_id: &str,
    target_group_id: Option<&str>,
) -> bool {
    if !can_promote_tab_to_workspace(state, source_pane, tab_id) {
        return false;
    }
    if let Some(group_id) = target_group_id {
        if state.borrow().sidebar.group(group_id).is_none() {
            return false;
        }
    }

    let Some(title) = pane::tab_title(source_pane, tab_id) else {
        return false;
    };
    let tab_cwd = pane::tab_working_directory(source_pane, tab_id);
    let seed = {
        let app_state = state.borrow();
        let source = app_state
            .workspace_for_pane_widget(source_pane)
            .map(|workspace| WorkspaceSeedSource {
                workspace_cwd: workspace.cwd.borrow().clone(),
                workspace_folder_path: workspace.folder_path.clone(),
            })
            .unwrap_or(WorkspaceSeedSource {
                workspace_cwd: None,
                workspace_folder_path: None,
            });
        tab_drag_workspace_seed(source, &title, tab_cwd)
    };
    let context = GuiHookContext {
        workspace_name: Some(seed.name.clone()),
        folder: seed.folder_path.clone().or_else(|| seed.cwd.clone()),
        ..GuiHookContext::default()
    };
    // A skipped default leaves the tab where it is.
    if !gui_hooks::run_gui_hook(state, GuiHookEvent::OnWorkspaceCreate, &context) {
        return false;
    }
    let previous_active_workspace_id = {
        let app_state = state.borrow();
        app_state
            .active_workspace()
            .map(|workspace| workspace.id.clone())
    };

    let shortcuts = {
        let app_state = state.borrow();
        app_state.shortcuts.clone()
    };
    let new_workspace_id = uuid::Uuid::new_v4().to_string();
    let autostart_command = Rc::new(RefCell::new(None));
    let stack_name = format!("ws-{new_workspace_id}");
    let pane = create_pane_for_workspace(
        state,
        &shortcuts,
        &new_workspace_id,
        seed.cwd.as_deref(),
        autostart_command.clone(),
        PaneCreationOptions {
            initial_state: None,
            skip_default_tab: true,
            suppress_initial_autostart: false,
            initial_command: None,
        },
    );
    let split_container = SplitTreeContainer::new(state, pane.clone().upcast());
    let root = split_container.widget().clone();

    let show_workspace_path = state
        .borrow()
        .config
        .borrow()
        .appearance
        .show_workspace_path;
    let (row, name_label, favorite_button, notify_dot, notify_label, path_label, close_button) =
        build_sidebar_row(&seed.name, seed.folder_path.as_deref(), show_workspace_path);
    // Wire close button
    {
        let state = state.clone();
        let ws_id = new_workspace_id.clone();
        close_button.connect_clicked(move |_| {
            close_workspace_from_gui(&state, &ws_id);
        });
    }
    let (indicator_button, indicator_unread_dot) = build_workspace_indicator(&seed.name);
    // Wire indicator pill click
    {
        let state = state.clone();
        let ws_id = new_workspace_id.clone();
        indicator_button.connect_clicked(move |_| {
            let (idx, row, sidebar_list) = {
                let s = state.borrow();
                let Some(idx) = s.workspaces.iter().position(|w| w.id == ws_id) else {
                    return;
                };
                (
                    idx,
                    s.workspaces[idx].sidebar_row.clone(),
                    s.sidebar_list.clone(),
                )
            };
            switch_workspace(&state, idx);
            select_sidebar_row_silently(&state, &sidebar_list, &row);
        });
    }
    let row_clone = row.clone();
    {
        let mut app_state = state.borrow_mut();
        app_state.stack.add_named(&root, Some(&stack_name));
        app_state.sidebar_list.append(&row);
        app_state.indicator_box.append(&indicator_button);
        install_workspace_row_interactions(state, &new_workspace_id, &row, &favorite_button);

        app_state.workspaces.push(Workspace {
            id: new_workspace_id.clone(),
            name: seed.name.clone(),
            root: root.clone().upcast(),
            split_container,
            sidebar_row: row,
            name_label,
            favorite_button,
            notify_dot,
            notify_label,
            unread: false,
            manual_unread: false,
            unread_visual: Cell::new(None),
            color: None,
            cwd: Rc::new(RefCell::new(seed.cwd.clone())),
            folder_path: seed.folder_path.clone(),
            autostart_command,
            path_label,
            indicator_button,
            indicator_unread_dot,
        });
        app_state
            .sidebar
            .push_workspace(new_workspace_id.clone(), false);
        if let Some(prev_id) = app_state
            .workspaces
            .get(app_state.active_idx)
            .map(|ws| ws.id.clone())
            .filter(|id| id != &new_workspace_id)
        {
            app_state.last_workspace_id = Some(prev_id);
        }
        app_state.active_idx = app_state.workspaces.len() - 1;
        sync_indicator_active_state(&app_state);
    }
    // Without the borrow: the switch unmaps the old workspace, and handlers
    // that run then read the state.
    let stack = state.borrow().stack.clone();
    stack.set_visible_child_name(&stack_name);

    {
        let sidebar_list = state.borrow().sidebar_list.clone();
        select_sidebar_row_silently(state, &sidebar_list, &row_clone);
    }
    // The row selection does not switch workspaces here (the new one is
    // already active), so a collapsed group still shows the one left behind.
    sidebar_groups::sync_row_visibility(state);

    if pane::move_tab_to_pane(source_pane, tab_id, &pane.clone().upcast()) {
        if let Some(group_id) = target_group_id {
            let _ = sidebar_groups::set_workspace_group(state, &new_workspace_id, Some(group_id));
        }
        apply_top_bar_mode(state);
        request_session_save(state);
        let context = GuiHookContext {
            workspace_id: Some(new_workspace_id),
            ..context
        };
        gui_hooks::notify_gui_hook(state, GuiHookEvent::AfterWorkspaceCreate, &context);
        return true;
    }
    close_workspace_by_id_internal(
        state,
        &new_workspace_id,
        false,
        previous_active_workspace_id.as_deref(),
    );
    false
}

fn install_workspace_row_interactions(
    state: &State,
    workspace_id: &str,
    row: &gtk::ListBoxRow,
    favorite_button: &gtk::Button,
) {
    let right_click = gtk::GestureClick::new();
    right_click.set_button(3);
    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        let r = row.clone();
        right_click.connect_pressed(move |_, _, _, _| {
            show_workspace_context_menu(&state, &workspace_id, &r);
        });
    }
    row.add_controller(right_click);

    // Double-left-click anywhere on the row starts inline rename.
    let double_click = gtk::GestureClick::new();
    double_click.set_button(1);
    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        double_click.connect_pressed(move |gesture, n_press, _, _| {
            if n_press == 2 {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                begin_workspace_inline_rename(&state, &workspace_id);
            }
        });
    }
    row.add_controller(double_click);

    let drag_source = gtk::DragSource::new();
    drag_source.set_actions(gtk::gdk::DragAction::MOVE);
    {
        let workspace_id = workspace_id.to_string();
        drag_source.connect_prepare(move |_, _, _| {
            let payload = glib::Value::from(&workspace_id);
            Some(gtk::gdk::ContentProvider::for_value(&payload))
        });
    }
    {
        let state = state.clone();
        let row = row.clone();
        let workspace_id = workspace_id.to_string();
        drag_source.connect_drag_begin(move |source, _| {
            let mut s = state.borrow_mut();
            s.workspace_dragging = Some(workspace_id.clone());
            set_new_workspace_drop_mode(&s.new_ws_btn, true);
            drop(s);
            pane::set_workspace_dragging_all(true);
            let icon = gtk::WidgetPaintable::new(Some(&row));
            source.set_icon(Some(&icon), 0, 0);
        });
    }
    {
        let state = state.clone();
        drag_source.connect_drag_end(move |_, _, _| {
            let mut s = state.borrow_mut();
            s.workspace_dragging = None;
            set_new_workspace_drop_mode(&s.new_ws_btn, false);
            s.new_ws_btn
                .remove_css_class("limux-sidebar-btn-trash-hover");
            pane::set_workspace_dragging_all(false);
        });
    }
    row.add_controller(drag_source);

    let drop_target = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
    drop_target.set_preload(true);
    let hover_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let drop_handled = Rc::new(Cell::new(false));
    let drop_indicator: Rc<Cell<Option<&'static str>>> = Rc::new(Cell::new(None));
    let set_drop_indicator =
        |row: &gtk::ListBoxRow, slot: &Cell<Option<&'static str>>, next: Option<&'static str>| {
            let prev = slot.replace(next);
            if prev == next {
                return;
            }
            if let Some(class) = prev {
                row.remove_css_class(class);
            }
            if let Some(class) = next {
                row.add_css_class(class);
            }
        };
    {
        let r = row.clone();
        let state = state.clone();
        let hover_timer = hover_timer.clone();
        let target_workspace_id = workspace_id.to_string();
        let drop_handled = drop_handled.clone();
        let drop_indicator = drop_indicator.clone();
        drop_target.connect_motion(move |_, _x, y| {
            drop_handled.set(false);
            let h = r.height() as f64;

            let (dragged_workspace, dragging_group) = {
                let s = state.borrow();
                (s.workspace_dragging.clone(), s.group_dragging.is_some())
            };
            let next_class = match dragged_workspace {
                Some(ref dragged_workspace_id) if dragged_workspace_id != &target_workspace_id => {
                    Some(if y < h / 2.0 {
                        "limux-drop-above"
                    } else {
                        "limux-drop-below"
                    })
                }
                None if dragging_group => Some(if y < h / 2.0 {
                    "limux-drop-above"
                } else {
                    "limux-drop-below"
                }),
                None => Some("limux-tab-drop-target"),
                _ => None,
            };
            set_drop_indicator(&r, &drop_indicator, next_class);

            // Hovering a dragged group over a row must not switch workspaces.
            if hover_timer.borrow().is_none() && !dragging_group {
                let state = state.clone();
                let target_workspace_id = target_workspace_id.clone();
                let hover_timer = hover_timer.clone();
                let drop_handled = drop_handled.clone();
                let timer_for_callback = hover_timer.clone();
                let source = glib::timeout_add_local_once(
                    std::time::Duration::from_millis(500),
                    move || {
                        *timer_for_callback.borrow_mut() = None;
                        if drop_handled.get() {
                            return;
                        }
                        let (target_idx, sidebar_row, sidebar_list) = {
                            let app_state = state.borrow();
                            let idx = app_state
                                .workspaces
                                .iter()
                                .position(|workspace| workspace.id == target_workspace_id);
                            let sidebar_row = idx.and_then(|idx| {
                                app_state
                                    .workspaces
                                    .get(idx)
                                    .map(|workspace| workspace.sidebar_row.clone())
                            });
                            (idx, sidebar_row, app_state.sidebar_list.clone())
                        };
                        if let Some(target_idx) = target_idx {
                            switch_workspace(&state, target_idx);
                        }
                        if let Some(sidebar_row) = sidebar_row {
                            select_sidebar_row_silently(&state, &sidebar_list, &sidebar_row);
                        }
                    },
                );
                *hover_timer.borrow_mut() = Some(source);
            }
            gtk::gdk::DragAction::MOVE
        });
    }
    {
        let r = row.clone();
        let hover_timer = hover_timer.clone();
        let drop_indicator = drop_indicator.clone();
        drop_target.connect_leave(move |_| {
            set_drop_indicator(&r, &drop_indicator, None);
            if let Some(source) = hover_timer.borrow_mut().take() {
                source.remove();
            }
        });
    }
    {
        let state = state.clone();
        let target_workspace_id = workspace_id.to_string();
        let r = row.clone();
        let hover_timer = hover_timer.clone();
        let drop_handled = drop_handled.clone();
        drop_target.connect_drop(move |_dt, value, _, y| {
            drop_handled.set(true);
            set_drop_indicator(&r, &drop_indicator, None);
            if let Some(source) = hover_timer.borrow_mut().take() {
                source.remove();
            }
            if let Ok(payload) = value.get::<String>() {
                let drop_below = y >= r.height() as f64 / 2.0;
                if let Some(group_id) = payload.strip_prefix(sidebar_groups::GROUP_DRAG_PREFIX) {
                    let placement = if drop_below {
                        Placement::After
                    } else {
                        Placement::Before
                    };
                    return sidebar_groups::move_group(
                        &state,
                        group_id,
                        &RowRef::Workspace(target_workspace_id.clone()),
                        placement,
                    );
                }
                if payload.contains(':') {
                    return handle_tab_drop_to_workspace(&state, &target_workspace_id, &payload);
                }
                if payload != target_workspace_id {
                    return reorder_workspace_by_id(
                        &state,
                        &payload,
                        &target_workspace_id,
                        drop_below,
                    );
                }
            }
            false
        });
    }
    row.add_controller(drop_target);

    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        favorite_button.connect_clicked(move |_| {
            toggle_workspace_favorite(&state, &workspace_id);
        });
    }
}

/// Add a workspace the user asked for. With the folder prompt on, the hook
/// runs once a folder is chosen, so a cancelled prompt runs no hook.
fn add_workspace_from_gui(state: &State) {
    let prompt_for_folder = {
        let s = state.borrow();
        s.workspaces.is_empty() || s.config.borrow().workspace.prompt_for_folder_on_create
    };
    // A hook that skips the default action replaces the folder prompt too.
    if prompt_for_folder && !gui_hooks::hook_skips_default(state, GuiHookEvent::OnWorkspaceCreate) {
        show_workspace_path_dialog(state);
        return;
    }

    let folder = dirs::home_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    let folder_path = folder.to_string_lossy().to_string();
    let name = folder
        .file_name()
        .map(|segment| segment.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| folder_path.clone());
    create_workspace_from_gui(state, &name, &folder_path);
}

/// Create a workspace in `folder_path` after its GUI hook.
fn create_workspace_from_gui(state: &State, name: &str, folder_path: &str) {
    let context = GuiHookContext {
        workspace_name: Some(name.to_string()),
        folder: Some(folder_path.to_string()),
        ..GuiHookContext::default()
    };
    if gui_hooks::run_gui_hook(state, GuiHookEvent::OnWorkspaceCreate, &context) {
        create_workspace_with_folder(state, name, folder_path);
        gui_hooks::notify_workspace_created(state, context);
    }
}

fn active_window(state: &State) -> Option<gtk::Window> {
    let s = state.borrow();
    s.stack
        .root()
        .and_then(|root| root.downcast::<gtk::Window>().ok())
}

fn show_workspace_path_dialog(state: &State) {
    let dialog = gtk::Window::builder()
        .title("Open Folder as Workspace")
        .modal(true)
        .default_width(520)
        .build();
    if let Some(window) = active_window(state) {
        dialog.set_transient_for(Some(&window));
    }

    let default_folder = dirs::home_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    let entry = gtk::Entry::builder()
        .text(default_folder.to_string_lossy())
        .hexpand(true)
        .activates_default(true)
        .build();
    let browse_button = gtk::Button::with_label("Browse...");
    let error_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .visible(false)
        .wrap(true)
        .build();
    error_label.add_css_class("error");

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();

    let path_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    path_row.append(&entry);
    path_row.append(&browse_button);
    content.append(&path_row);
    content.append(&error_label);

    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .halign(gtk::Align::End)
        .spacing(8)
        .build();
    let cancel_button = gtk::Button::with_label("Cancel");
    let open_button = gtk::Button::with_label("Open");
    open_button.add_css_class("suggested-action");
    buttons.append(&cancel_button);
    buttons.append(&open_button);
    content.append(&buttons);
    dialog.set_child(Some(&content));

    entry.grab_focus();
    entry.select_region(0, -1);
    let state_for_open = state.clone();
    let entry_for_open = entry.clone();
    let error_label_for_open = error_label.clone();
    let dialog_for_open = dialog.clone();
    open_button.connect_clicked(move |_| {
        match validate_workspace_folder_input(entry_for_open.text().as_str()) {
            Ok(selection) => {
                create_workspace_from_gui(
                    &state_for_open,
                    &selection.name,
                    selection.path_text.as_str(),
                );
                dialog_for_open.close();
            }
            Err(message) => {
                error_label_for_open.set_label(&message);
                error_label_for_open.set_visible(true);
                entry_for_open.grab_focus();
            }
        }
    });

    let open_button_for_entry = open_button.clone();
    entry.connect_activate(move |_| {
        open_button_for_entry.emit_clicked();
    });

    let entry_for_browse = entry.clone();
    let error_label_for_browse = error_label.clone();
    let browse_button_for_browse = browse_button.clone();
    let transient_for_browse = active_window(state);
    browse_button.connect_clicked(move |_| {
        error_label_for_browse.set_visible(false);
        browse_button_for_browse.set_sensitive(false);

        let picker = gtk::FileDialog::builder()
            .title("Choose Workspace Folder")
            .accept_label("Choose")
            .modal(true)
            .build();

        if let Ok(selection) = validate_workspace_folder_input(entry_for_browse.text().as_str()) {
            picker.set_initial_folder(Some(&gio::File::for_path(selection.path_text)));
        }

        let entry_for_result = entry_for_browse.clone();
        let error_label_for_result = error_label_for_browse.clone();
        let browse_button_for_result = browse_button_for_browse.clone();
        picker.select_folder(
            transient_for_browse.as_ref(),
            None::<&gio::Cancellable>,
            move |result| {
                browse_button_for_result.set_sensitive(true);
                match result {
                    Ok(file) => {
                        if let Some(path) = file.path() {
                            entry_for_result.set_text(&path.to_string_lossy());
                            entry_for_result.grab_focus();
                            entry_for_result.set_position(-1);
                        }
                    }
                    Err(err) if is_workspace_picker_cancel(&err) => {}
                    Err(err) => {
                        error_label_for_result.set_label(&format!("Folder picker failed: {err}"));
                        error_label_for_result.set_visible(true);
                    }
                }
            },
        );
    });

    let dialog_for_cancel = dialog.clone();
    cancel_button.connect_clicked(move |_| {
        dialog_for_cancel.close();
    });

    // ESC key handler to close the dialog
    let dialog_for_key = dialog.clone();
    let key_controller = gtk::EventControllerKey::new();
    key_controller.connect_key_pressed(move |_controller, keyval, _keycode, _modifier| {
        if keyval == gtk::gdk::Key::Escape {
            dialog_for_key.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(key_controller);

    dialog.present();
}

fn is_workspace_picker_cancel(err: &glib::Error) -> bool {
    matches!(
        err.kind::<gtk::DialogError>(),
        Some(gtk::DialogError::Cancelled | gtk::DialogError::Dismissed)
    )
}

#[derive(Debug)]
struct WorkspaceFolderSelection {
    name: String,
    path_text: String,
}

fn validate_workspace_folder_input(input: &str) -> Result<WorkspaceFolderSelection, String> {
    let home_dir = dirs::home_dir();
    let current_dir = std::env::current_dir().ok();
    validate_workspace_folder_input_with_dirs(input, home_dir.as_deref(), current_dir.as_deref())
}

fn validate_workspace_folder_input_with_dirs(
    input: &str,
    home_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> Result<WorkspaceFolderSelection, String> {
    let path = workspace_folder_path_from_input(input, home_dir, current_dir)?;
    let metadata =
        std::fs::metadata(&path).map_err(|err| format!("Cannot open {}: {err}", path.display()))?;
    if !metadata.is_dir() {
        return Err(format!("{} is not a folder", path.display()));
    }

    let path_text = path.to_string_lossy().to_string();
    let name = path
        .file_name()
        .map(|segment| segment.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path_text.clone());
    Ok(WorkspaceFolderSelection { name, path_text })
}

fn workspace_folder_path_from_input(
    input: &str,
    home_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Enter a folder path".to_string());
    }

    let expanded = if trimmed == "~" {
        home_dir
            .ok_or_else(|| "Home directory is unavailable".to_string())?
            .to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home_dir
            .ok_or_else(|| "Home directory is unavailable".to_string())?
            .join(rest)
    } else {
        PathBuf::from(trimmed)
    };

    if expanded.is_absolute() {
        Ok(expanded)
    } else if let Some(current_dir) = current_dir {
        Ok(current_dir.join(expanded))
    } else {
        Err("Current directory is unavailable".to_string())
    }
}

fn create_workspace_with_folder(state: &State, name: &str, folder_path: &str) {
    let workspace = workspace_state_with_folder(name, folder_path);
    add_workspace_from_state(state, &workspace);
    request_session_save(state);
}

fn workspace_state_with_folder(name: &str, folder_path: &str) -> WorkspaceState {
    WorkspaceState {
        id: None,
        name: name.to_string(),
        favorite: false,
        cwd: Some(folder_path.to_string()),
        folder_path: Some(folder_path.to_string()),
        autostart_command: None,
        color: None,
        group_id: None,
        layout: LayoutNodeState::Pane(PaneState::fallback(Some(folder_path))),
    }
}

fn initial_workspace_state(home_dir: Option<&Path>, current_dir: Option<&Path>) -> WorkspaceState {
    let folder = home_dir.or(current_dir).unwrap_or_else(|| Path::new("/"));
    let folder_path = folder.to_string_lossy();
    let name = folder
        .file_name()
        .map(|segment| segment.to_string_lossy())
        .filter(|segment| !segment.is_empty())
        .unwrap_or_else(|| folder_path.clone());
    workspace_state_with_folder(&name, &folder_path)
}

fn dispatch_control_command(command: ControlCommand) {
    CONTROL_STATE.with(|slot| {
        let state = slot.borrow().clone();
        if let Some(state) = state {
            gui_hooks::handling_socket_command(|| handle_control_command(&state, command));
        } else {
            command.respond(Err(crate::control_bridge::BridgeError::internal(
                "control bridge not initialized",
            )));
        }
    });
}

fn after_containers_rebuilt(
    source: Option<Rc<SplitTreeContainer>>,
    dest: Rc<SplitTreeContainer>,
    f: impl FnOnce() + 'static,
) {
    match source {
        Some(source) if !Rc::ptr_eq(&source, &dest) => {
            source.after_pending_rebuild(move || {
                dest.after_pending_rebuild(f);
            });
        }
        _ => dest.after_pending_rebuild(f),
    }
}

fn break_tabs_into_new_workspace(
    state: &State,
    source_pane: &gtk::Widget,
    tabs_to_move: &[String],
) -> Result<(Rc<SplitTreeContainer>, serde_json::Value), BridgeError> {
    let Some(first_tab_id) = tabs_to_move.first() else {
        return Err(BridgeError::not_found("surface not found"));
    };
    let active_seed_tab = pane::active_tab_in_pane(source_pane);
    let seed_tab_id =
        pane::preserved_active_tab_for_batch_move(active_seed_tab.as_deref(), tabs_to_move)
            .unwrap_or(first_tab_id.as_str());
    let Some(title) = pane::tab_title(source_pane, seed_tab_id) else {
        return Err(BridgeError::not_found("surface not found"));
    };
    let tab_cwd = pane::tab_working_directory(source_pane, seed_tab_id);
    let (seed, previous_active_workspace_id, shortcuts) = {
        let app_state = state.borrow();
        let source = app_state
            .workspace_for_widget(source_pane)
            .map(|workspace| WorkspaceSeedSource {
                workspace_cwd: workspace.cwd.borrow().clone(),
                workspace_folder_path: workspace.folder_path.clone(),
            })
            .unwrap_or(WorkspaceSeedSource {
                workspace_cwd: None,
                workspace_folder_path: None,
            });
        (
            tab_drag_workspace_seed(source, &title, tab_cwd),
            app_state
                .active_workspace()
                .map(|workspace| workspace.id.clone()),
            app_state.shortcuts.clone(),
        )
    };

    let new_workspace_id = uuid::Uuid::new_v4().to_string();
    let autostart_command = Rc::new(RefCell::new(None));
    let stack_name = format!("ws-{new_workspace_id}");
    let dest_pane = create_pane_for_workspace(
        state,
        &shortcuts,
        &new_workspace_id,
        seed.cwd.as_deref(),
        autostart_command.clone(),
        PaneCreationOptions {
            initial_state: None,
            skip_default_tab: true,
            suppress_initial_autostart: true,
            initial_command: None,
        },
    );
    let split_container = SplitTreeContainer::new(state, dest_pane.clone().upcast());
    let root = split_container.widget().clone();

    let show_workspace_path = state
        .borrow()
        .config
        .borrow()
        .appearance
        .show_workspace_path;
    let (row, name_label, favorite_button, notify_dot, notify_label, path_label, close_button) =
        build_sidebar_row(&seed.name, seed.folder_path.as_deref(), show_workspace_path);
    {
        let state = state.clone();
        let ws_id = new_workspace_id.clone();
        close_button.connect_clicked(move |_| {
            close_workspace_from_gui(&state, &ws_id);
        });
    }
    let (indicator_button, indicator_unread_dot) = build_workspace_indicator(&seed.name);
    {
        let state = state.clone();
        let ws_id = new_workspace_id.clone();
        indicator_button.connect_clicked(move |_| {
            let (idx, row, sidebar_list) = {
                let s = state.borrow();
                let Some(idx) = s.workspaces.iter().position(|w| w.id == ws_id) else {
                    return;
                };
                (
                    idx,
                    s.workspaces[idx].sidebar_row.clone(),
                    s.sidebar_list.clone(),
                )
            };
            switch_workspace(&state, idx);
            select_sidebar_row_silently(&state, &sidebar_list, &row);
        });
    }
    let row_clone = row.clone();
    {
        let mut app_state = state.borrow_mut();
        app_state.stack.add_named(&root, Some(&stack_name));
        app_state.sidebar_list.append(&row);
        app_state.indicator_box.append(&indicator_button);
        install_workspace_row_interactions(state, &new_workspace_id, &row, &favorite_button);

        if let Some(prev_id) = app_state
            .workspaces
            .get(app_state.active_idx)
            .map(|ws| ws.id.clone())
            .filter(|id| id != &new_workspace_id)
        {
            app_state.last_workspace_id = Some(prev_id);
        }
        app_state.workspaces.push(Workspace {
            id: new_workspace_id.clone(),
            name: seed.name.clone(),
            root: root.clone().upcast(),
            split_container: split_container.clone(),
            sidebar_row: row,
            name_label,
            favorite_button,
            notify_dot,
            notify_label,
            unread: false,
            manual_unread: false,
            unread_visual: Cell::new(None),
            color: None,
            cwd: Rc::new(RefCell::new(seed.cwd.clone())),
            folder_path: seed.folder_path.clone(),
            autostart_command,
            path_label,
            indicator_button,
            indicator_unread_dot,
        });
        app_state
            .sidebar
            .push_workspace(new_workspace_id.clone(), false);
        app_state.active_idx = app_state.workspaces.len() - 1;
        sync_indicator_active_state(&app_state);
    }
    // Without the borrow: the switch unmaps the old workspace, and handlers
    // that run then read the state.
    let stack = state.borrow().stack.clone();
    stack.set_visible_child_name(&stack_name);

    {
        let sidebar_list = state.borrow().sidebar_list.clone();
        select_sidebar_row_silently(state, &sidebar_list, &row_clone);
    }
    sidebar_groups::sync_row_visibility(state);

    let dest_widget: gtk::Widget = dest_pane.upcast();
    let moved_any = pane::move_tabs_preserving_active(source_pane, tabs_to_move, &dest_widget);
    if !moved_any {
        close_workspace_by_id_internal(
            state,
            &new_workspace_id,
            false,
            previous_active_workspace_id.as_deref(),
        );
        return Err(BridgeError::conflict(
            "failed to move surface to new workspace",
        ));
    }

    apply_top_bar_mode(state);
    request_session_save(state);

    let Some(summary) = pane::active_surface_summary(&dest_widget) else {
        return Err(BridgeError::internal(
            "pane.break did not produce a surface",
        ));
    };
    note_workspace_pane_focus(&mut state.borrow_mut(), &new_workspace_id, summary.pane_id);

    let payload = serde_json::json!({
        "workspace_id": new_workspace_id,
        "workspace_ref": workspace_ref(&new_workspace_id),
        "pane_id": summary.pane_id.to_string(),
        "pane_ref": pane_ref(summary.pane_id),
        "surface_id": summary.surface_id,
        "surface_ref": surface_ref(&summary.surface_id),
        "ok": true,
    });
    Ok((split_container, payload))
}

fn handle_control_command(state: &State, command: ControlCommand) {
    let ambiguous = command
        .workspace_target()
        .and_then(|target| ambiguous_workspace_name(&state.borrow(), target));
    if let Some(error) = ambiguous {
        command.respond(Err(error));
        return;
    }
    match command {
        ControlCommand::Identify { caller, reply } => {
            let result = {
                let focused = focused_surface_payload(state).unwrap_or(serde_json::Value::Null);
                serde_json::json!({
                    "name": "limux-control",
                    "protocol": "v1+v2",
                    "version": env!("CARGO_PKG_VERSION"),
                    "focused": focused,
                    "caller": caller.unwrap_or_else(|| focused.clone()),
                })
            };
            let _ = reply.send(Ok(result));
        }
        ControlCommand::ActivateWindow {
            activation_token,
            reply,
        } => {
            let window = state.borrow().window.clone();
            present_existing_window(&window, activation_token.as_deref());
            let _ = reply.send(Ok(serde_json::json!({ "presented": true })));
        }
        ControlCommand::SaveSession { reply } => {
            save_session_for_rpc(state, reply);
        }
        ControlCommand::CurrentWorkspace { reply } => {
            let result = {
                let app_state = state.borrow();
                workspace_payload(&app_state, app_state.active_idx)
            };
            let _ = reply.send(result.ok_or_else(|| {
                crate::control_bridge::BridgeError::not_found("no active workspace")
            }));
        }
        ControlCommand::ListWorkspaces { reply } => {
            let workspaces = {
                let app_state = state.borrow();
                let group_ids = app_state.sidebar.workspace_group_ids();
                app_state
                    .workspaces
                    .iter()
                    .enumerate()
                    .map(|(index, workspace)| {
                        let group_id = group_ids.get(workspace.id.as_str()).copied();
                        workspace_row_with_group(&app_state, index, workspace, group_id)
                    })
                    .collect::<Vec<_>>()
            };
            let _ = reply.send(Ok(serde_json::json!({ "workspaces": workspaces })));
        }
        ControlCommand::ListPanes { target, reply } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let result = {
                let app_state = state.borrow();
                pane_list_payload(state, &app_state.workspaces[index])
            };
            let _ = reply.send(Ok(result));
        }
        ControlCommand::ListPaneSurfaces {
            target,
            pane_id,
            reply,
        } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let pane_filter = pane_id
                .as_deref()
                .and_then(parse_pane_handle)
                .or_else(|| pane_id.as_deref().and_then(|raw| raw.parse::<u32>().ok()));
            if pane_id.is_some() && pane_filter.is_none() {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::invalid_params(
                    "pane.surfaces requires a valid pane_id",
                )));
                return;
            }

            let result = {
                let app_state = state.borrow();
                surface_list_payload(state, &app_state.workspaces[index], pane_filter)
            };

            if pane_id.is_some()
                && result["surfaces"]
                    .as_array()
                    .is_some_and(|surfaces| surfaces.is_empty())
            {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "pane not found",
                )));
                return;
            }

            let _ = reply.send(Ok(result));
        }
        ControlCommand::CreatePane { request, reply } => {
            let source_pane_id = request
                .source_pane_id
                .as_deref()
                .and_then(parse_pane_handle);
            if request.source_pane_id.is_some() && source_pane_id.is_none() {
                let _ = reply.send(Err(BridgeError::invalid_params(
                    "pane.create requires a valid pane_id",
                )));
                return;
            }

            let direction = PaneCreateDirection::from(request.direction);
            let resolved = match resolve_pane_create_target(
                state,
                &request.target,
                request.source_surface_id.as_deref(),
                source_pane_id,
                direction,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    let _ = reply.send(Err(pane_create_target_error(error)));
                    return;
                }
            };

            let workspace = {
                let app_state = state.borrow();
                app_state
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id == resolved.workspace_id)
                    .map(|workspace| (workspace.name.clone(), workspace.split_container.clone()))
            };
            let Some((workspace_name, split_container)) = workspace else {
                let _ = reply.send(Err(BridgeError::not_found("workspace not found")));
                return;
            };

            let initial_state = match request.pane_type {
                PaneCreateType::Terminal => None,
                PaneCreateType::Browser => Some(PaneState::browser_only(request.url.as_deref())),
            };
            let suppress_initial_autostart =
                matches!(request.pane_type, PaneCreateType::Browser) || request.command.is_some();

            let new_pane = split_pane(
                state,
                &resolved.workspace_id,
                &resolved.pane_widget,
                resolved.placement.orientation,
                SplitPaneOptions {
                    initial_state,
                    skip_default_tab: false,
                    inherit_active_directory: false,
                    new_pane_first: resolved.placement.new_pane_first,
                    persist: true,
                    suppress_initial_autostart,
                },
            );
            let Some(new_pane) = new_pane else {
                let _ = reply.send(Err(BridgeError::invalid_params(
                    "not enough room to split pane",
                )));
                return;
            };

            let Some(surface) = pane::active_surface_summary(&new_pane) else {
                let _ = reply.send(Err(BridgeError::internal(
                    "pane.create did not produce a surface",
                )));
                return;
            };

            let surface_id = surface.surface_id.clone();
            let response =
                pane_create_response_payload(&resolved.workspace_id, &workspace_name, surface);

            if let Some(command) = request.command {
                split_container.after_pending_rebuild(move || {
                    send_response_after_terminal_command(
                        "pane.create",
                        new_pane,
                        Some(surface_id),
                        command,
                        response,
                        reply,
                    );
                });
                return;
            }

            // The caller may target the new pane as soon as it has the reply.
            split_container.after_pending_rebuild(move || {
                let _ = reply.send(Ok(response));
            });
        }
        ControlCommand::ListSurfaces { target, reply } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let result = {
                let app_state = state.borrow();
                surface_list_payload(state, &app_state.workspaces[index], None)
            };
            let _ = reply.send(Ok(result));
        }
        ControlCommand::SurfaceHealth {
            target,
            surface_hint,
            reply,
        } => {
            let (index, surface) =
                match control_request_target(state, &target, surface_hint.as_deref(), false) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(error.bridge_error("surface not found")));
                        return;
                    }
                };

            crate::browser_sandbox::flush_ready_waiters();
            let result = {
                let app_state = state.borrow();
                surface_health_payload(state, &app_state.workspaces[index], surface)
            };
            // If the background probe transitioned to Ready while building the
            // payload, flush pending browser tab upgrades before replying so
            // `realized: true` never races ahead of WebView creation.
            crate::browser_sandbox::flush_ready_waiters();
            let _ = reply.send(result);
        }
        ControlCommand::CreateWorkspace {
            name,
            cwd,
            command,
            reply,
        } => {
            let home = dirs::home_dir()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_default();
            let folder_path = cwd.as_deref().unwrap_or(&home);
            let title = name.unwrap_or_else(|| {
                std::path::Path::new(folder_path)
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "workspace".to_string())
            });

            create_workspace_with_folder(state, &title, folder_path);

            let (result, workspace_root) = {
                let app_state = state.borrow();
                let root = app_state
                    .workspaces
                    .get(app_state.active_idx)
                    .map(|workspace| workspace.root.clone());
                (workspace_payload(&app_state, app_state.active_idx), root)
            };

            let Some(payload) = result else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::internal(
                    "workspace.create did not produce a workspace",
                )));
                return;
            };

            if let (Some(command), Some(root)) = (command, workspace_root) {
                send_response_after_terminal_command(
                    "workspace.create",
                    root,
                    None,
                    command,
                    payload,
                    reply,
                );
                return;
            }

            let _ = reply.send(Ok(payload));
        }
        ControlCommand::SelectWorkspace { target, reply } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let row = {
                let app_state = state.borrow();
                app_state.workspaces[index].sidebar_row.clone()
            };
            let sidebar_list = state.borrow().sidebar_list.clone();
            switch_workspace(state, index);
            select_sidebar_row_silently(state, &sidebar_list, &row);

            let result = {
                let app_state = state.borrow();
                workspace_payload(&app_state, index)
            };
            let _ = reply.send(result.ok_or_else(|| {
                crate::control_bridge::BridgeError::not_found("workspace not found")
            }));
        }
        ControlCommand::RenameWorkspace {
            target,
            title,
            reply,
        } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            {
                let mut app_state = state.borrow_mut();
                let workspace = &mut app_state.workspaces[index];
                workspace.name = title.clone();
                workspace.name_label.set_label(&title);
                update_indicator_label(&workspace.indicator_button, &title);
            }
            request_session_save(state);

            let result = {
                let app_state = state.borrow();
                workspace_payload(&app_state, index)
            };
            let _ = reply.send(result.ok_or_else(|| {
                crate::control_bridge::BridgeError::not_found("workspace not found")
            }));
        }
        ControlCommand::SetWorkspaceColor {
            target,
            color,
            reply,
        } => {
            let workspace_id = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
                    .map(|index| app_state.workspaces[index].id.clone())
            };
            let result = workspace_id
                .filter(|workspace_id| set_workspace_color(state, workspace_id, color))
                .and_then(|workspace_id| {
                    let app_state = state.borrow();
                    let index = app_state
                        .workspaces
                        .iter()
                        .position(|workspace| workspace.id == workspace_id)?;
                    workspace_payload(&app_state, index)
                });
            let _ = reply.send(result.ok_or_else(|| {
                crate::control_bridge::BridgeError::not_found("workspace not found")
            }));
        }
        ControlCommand::WorkspaceGroup { request, reply } => {
            let _ = reply.send(sidebar_groups::handle_group_request(state, request));
        }
        ControlCommand::GuiHook { request, reply } => {
            let _ = reply.send(gui_hooks::handle_gui_hook_request(state, request));
        }
        ControlCommand::CloseWorkspace { target, reply } => {
            let resolved = {
                let app_state = state.borrow();
                if app_state.workspaces.len() <= 1 {
                    None
                } else {
                    workspace_index_for_target(&app_state, &target)
                }
            };

            let Some(index) = resolved else {
                let can_close = state.borrow().workspaces.len() > 1;
                let error = if can_close {
                    crate::control_bridge::BridgeError::not_found("workspace not found")
                } else {
                    crate::control_bridge::BridgeError::conflict("cannot close workspace")
                };
                let _ = reply.send(Err(error));
                return;
            };

            let closed_workspace = {
                let app_state = state.borrow();
                workspace_payload(&app_state, index)
            };
            let workspace_id = state.borrow().workspaces[index].id.clone();
            close_workspace_by_id(state, &workspace_id);

            let _ = reply.send(closed_workspace.ok_or_else(|| {
                crate::control_bridge::BridgeError::not_found("workspace not found")
            }));
        }
        ControlCommand::SendText {
            target,
            surface_hint,
            text,
            reply,
        } => {
            let (index, surface) =
                match control_request_target(state, &target, surface_hint.as_deref(), true) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(error.bridge_error("terminal surface not found")));
                        return;
                    }
                };

            let target = control_terminal_target(state, index, surface);

            let Some((mut payload, handle)) = target else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "terminal surface not found",
                )));
                return;
            };

            if !handle.ensure_started() || !handle.send_text(&text) {
                let _ = reply.send(Err(terminal_not_started()));
                return;
            }
            handle.note_driven_input();
            if let Some(map) = payload.as_object_mut() {
                map.insert("ok".to_string(), serde_json::Value::Bool(true));
            }
            let _ = reply.send(Ok(payload));
        }
        ControlCommand::ReadSurfaceText {
            target,
            surface_hint,
            scrollback,
            lines,
            reply,
        } => {
            let (index, surface) =
                match control_request_target(state, &target, surface_hint.as_deref(), true) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(error.bridge_error("terminal surface not found")));
                        return;
                    }
                };

            let target = control_terminal_target(state, index, surface);

            let Some((mut payload, handle)) = target else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "terminal surface not found",
                )));
                return;
            };

            let Some(text) = handle.read_text_tail(scrollback, lines) else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::internal(
                    "surface.read_text failed",
                )));
                return;
            };
            if let Some(map) = payload.as_object_mut() {
                map.insert("text".to_string(), serde_json::Value::String(text));
            }
            let _ = reply.send(Ok(payload));
        }
        ControlCommand::CreateSurface {
            target,
            pane_hint,
            browser,
            url,
            reply,
        } => {
            let Some(index) = workspace_index_for_target(&state.borrow(), &target) else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let Some((pane_widget, _)) = control_pane_target(state, index, pane_hint.as_deref())
            else {
                let _ = reply.send(Err(BridgeError::not_found(
                    "pane not found in this workspace",
                )));
                return;
            };

            if browser {
                if let crate::browser_sandbox::ProbeState::Ready(Err(error)) =
                    crate::browser_sandbox::status_nonblocking_or_start()
                {
                    let _ = reply.send(Err(BridgeError::internal(error)));
                    return;
                }
                pane::add_browser_tab_to_pane_with_uri(&pane_widget, url.as_deref());
            } else {
                pane::add_terminal_tab_to_pane(&pane_widget);
            }

            let workspace_id = state.borrow().workspaces[index].id.clone();
            let surface_id = pane::active_surface_summary(&pane_widget).map(|s| s.surface_id);
            let _ = reply.send(Ok(serde_json::json!({
                "workspace_id": workspace_id,
                "workspace_ref": workspace_ref(&workspace_id),
                "surface_id": surface_id,
                "surface_ref": surface_id.as_deref().map(surface_ref),
                "ok": true,
            })));
        }
        ControlCommand::CloseSurface {
            target,
            surface_hint,
            reply,
        } => {
            let (index, surface) =
                match control_request_target(state, &target, surface_hint.as_deref(), false) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(error.bridge_error("surface not found")));
                        return;
                    }
                };

            let Some((pane_widget, pane_id, tab_id)) =
                control_surface_target(state, index, surface)
            else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "surface not found",
                )));
                return;
            };

            if !pane::close_tab_in_pane(&pane_widget, &tab_id) {
                // The only way this fails for a surface we just located is a
                // pinned tab, which deliberately refuses to close.
                let _ = reply.send(Err(crate::control_bridge::BridgeError::conflict(
                    "cannot close a pinned surface",
                )));
                return;
            }

            let _ = reply.send(Ok(serde_json::json!({
                "pane_id": pane_id,
                "pane_ref": pane_ref(pane_id),
                "surface_id": format!("{pane_id}:{tab_id}"),
                "ok": true,
            })));
        }
        ControlCommand::FocusSurface {
            target,
            surface_hint,
            reply,
        } => {
            let (index, surface) =
                match control_request_target(state, &target, surface_hint.as_deref(), false) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(error.bridge_error("surface not found")));
                        return;
                    }
                };

            let Some((pane_widget, pane_id, tab_id)) =
                control_surface_target(state, index, surface)
            else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "surface not found",
                )));
                return;
            };

            focus_control_surface(state, index, &pane_widget, &tab_id);

            let _ = reply.send(Ok(serde_json::json!({
                "pane_id": pane_id,
                "pane_ref": pane_ref(pane_id),
                "surface_id": format!("{pane_id}:{tab_id}"),
                "ok": true,
            })));
        }
        ControlCommand::FocusPane {
            target,
            pane_hint,
            reply,
        } => {
            let Some(index) = workspace_index_for_target(&state.borrow(), &target) else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let Some((pane_widget, pane_id)) =
                control_pane_target(state, index, pane_hint.as_deref())
            else {
                let _ = reply.send(Err(BridgeError::not_found(
                    "pane not found in this workspace",
                )));
                return;
            };
            let selected = state.borrow().active_idx == index;
            if let Some(tab_id) = pane::active_tab_in_pane(&pane_widget) {
                focus_control_surface(state, index, &pane_widget, &tab_id);
            }

            let _ = reply.send(Ok(serde_json::json!({
                "pane_id": pane_id,
                "pane_ref": pane_ref(pane_id),
                "ok": true,
                // Say so, rather than leaving the caller to wonder why their sidebar moved.
                "selected_workspace": !selected,
            })));
        }
        ControlCommand::TabAction {
            target,
            surface_hint,
            action,
            title,
            reply,
        } => {
            let (index, surface) =
                match control_request_target(state, &target, surface_hint.as_deref(), false) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(error.bridge_error("surface not found")));
                        return;
                    }
                };

            let Some((pane_widget, pane_id, tab_id)) =
                control_surface_target(state, index, surface)
            else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "surface not found",
                )));
                return;
            };

            let normalized = action.to_ascii_lowercase().replace('-', "_");
            let applied = match normalized.as_str() {
                "rename" | "set_title" => {
                    // An *absent* title is an error; an *empty* one is a request to
                    // clear the custom name and fall back to the process-derived title.
                    let Some(title) = title.as_deref() else {
                        let _ =
                            reply.send(Err(crate::control_bridge::BridgeError::invalid_params(
                                "rename requires title (pass an empty title to clear a \
                                 custom name)",
                            )));
                        return;
                    };
                    pane::rename_tab_in_pane(&pane_widget, &tab_id, title)
                }
                "pin" => pane::set_tab_pinned_in_pane(&pane_widget, &tab_id, true),
                "unpin" => pane::set_tab_pinned_in_pane(&pane_widget, &tab_id, false),
                "focus" => focus_control_surface(state, index, &pane_widget, &tab_id),
                "select" | "activate" => pane::activate_tab_in_pane(&pane_widget, &tab_id),
                "close" => pane::close_tab_in_pane(&pane_widget, &tab_id),
                other => {
                    let _ = reply.send(Err(crate::control_bridge::BridgeError::invalid_params(
                        format!("unsupported tab action: {other}"),
                    )));
                    return;
                }
            };

            if !applied {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::conflict(
                    "tab action rejected",
                )));
                return;
            }

            request_session_save(state);

            let _ = reply.send(Ok(serde_json::json!({
                "pane_id": pane_id,
                "pane_ref": pane_ref(pane_id),
                "surface_id": format!("{pane_id}:{tab_id}"),
                "action": normalized,
                "surface_ref": surface_ref(&format!("{pane_id}:{tab_id}")),
                "tab_id": tab_id,
                "tab_ref": format!("tab:{tab_id}"),
                "ok": true,
            })));
        }
        ControlCommand::SendKey {
            target,
            surface_hint,
            key,
            reply,
        } => {
            let (index, surface) =
                match control_request_target(state, &target, surface_hint.as_deref(), true) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(error.bridge_error("terminal surface not found")));
                        return;
                    }
                };

            let target = control_terminal_target(state, index, surface);

            let Some((mut payload, handle)) = target else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "terminal surface not found",
                )));
                return;
            };

            if !handle.ensure_started() {
                let _ = reply.send(Err(terminal_not_started()));
                return;
            }
            if !handle.send_key(&key) {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::invalid_params(
                    "unsupported key",
                )));
                return;
            }
            handle.note_driven_input();
            if let Some(map) = payload.as_object_mut() {
                map.insert("ok".to_string(), serde_json::Value::Bool(true));
            }
            let _ = reply.send(Ok(payload));
        }
        ControlCommand::CreateNotification {
            target,
            surface_hint,
            title,
            subtitle,
            body,
            reply,
        } => {
            // A notification lands on its source tab in any workspace, the
            // requested one first, else on the requested workspace itself.
            let resolved = workspace_index_for_target(&state.borrow(), &target);

            let Some(preferred_index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let (index, tab_target) = match surface_hint
                .as_deref()
                .map(|surface| surface_tab_target(state, preferred_index, false, surface, false))
            {
                Some(pane::HintResolution::Unique((index, pane_id, tab_id))) => {
                    (index, Some((pane_id, tab_id)))
                }
                _ => (preferred_index, None),
            };

            let (ws_id, root, workspace_is_active, window_active) = {
                let s = state.borrow();
                let workspace = &s.workspaces[index];
                (
                    workspace.id.clone(),
                    workspace.root.clone(),
                    index == s.active_idx,
                    s.window.is_active(),
                )
            };

            // Build the sidebar message: title becomes the bold prefix,
            // subtitle + body are joined with " — " for the body text.
            let combined_body = match (subtitle.is_empty(), body.is_empty()) {
                (true, true) => String::new(),
                (true, false) => body.clone(),
                (false, true) => subtitle.clone(),
                (false, false) => format!("{subtitle} — {body}"),
            };
            let message = workspace_notification_message(&title, &combined_body);
            let source_focused = tab_target.as_ref().is_some_and(|(pane_id, tab_id)| {
                window_active
                    && workspace_is_active
                    && pane::tab_is_visible_in_workspace(&ws_id, &root, *pane_id, tab_id)
            });
            let target = DesktopNotificationTarget {
                workspace_id: ws_id.clone(),
                pane_id: tab_target.as_ref().map(|(pane_id, _)| *pane_id),
                tab_id: tab_target.map(|(_, tab_id)| tab_id),
            };
            if let Some(request) =
                mark_workspace_unread_with_message(state, &ws_id, &message, source_focused, target)
            {
                show_desktop_notification(state, request);
            }

            let payload = serde_json::json!({
                "ok": true,
                "workspace_id": ws_id,
                "workspace_ref": workspace_ref(&ws_id),
                "title": title,
                "subtitle": subtitle,
                "body": body,
            });
            let _ = reply.send(Ok(payload));
        }
        ControlCommand::RelativeWorkspace { delta, reply } => {
            let selected = {
                let app_state = state.borrow();
                let len = app_state.workspaces.len();
                if len == 0 {
                    None
                } else {
                    let index = if len == 1 {
                        0
                    } else {
                        ((app_state.active_idx as i32 + delta).rem_euclid(len as i32)) as usize
                    };
                    Some((
                        index,
                        app_state.workspaces[index].sidebar_row.clone(),
                        app_state.sidebar_list.clone(),
                    ))
                }
            };
            let Some((index, row, sidebar_list)) = selected else {
                let _ = reply.send(Err(BridgeError::not_found("workspace not found")));
                return;
            };
            switch_workspace(state, index);
            select_sidebar_row_silently(state, &sidebar_list, &row);
            let result = {
                let app_state = state.borrow();
                workspace_payload(&app_state, index)
            };
            let _ = reply.send(result.ok_or_else(|| BridgeError::not_found("workspace not found")));
        }
        ControlCommand::LastWorkspace { reply } => {
            let Some(index) = switch_to_recent_workspace(state) else {
                let _ = reply.send(Err(BridgeError::not_found("last workspace not found")));
                return;
            };
            let result = {
                let app_state = state.borrow();
                workspace_payload(&app_state, index)
            };
            let _ = reply
                .send(result.ok_or_else(|| BridgeError::not_found("last workspace not found")));
        }
        ControlCommand::SwapPanes {
            target,
            first_pane_id,
            second_pane_id,
            reply,
        } => {
            let Some(first_id) = parse_pane_handle(&first_pane_id) else {
                let _ = reply.send(Err(BridgeError::invalid_params(
                    "pane.swap requires a valid first_pane_id",
                )));
                return;
            };
            let Some(second_id) = parse_pane_handle(&second_pane_id) else {
                let _ = reply.send(Err(BridgeError::invalid_params(
                    "pane.swap requires a valid second_pane_id",
                )));
                return;
            };

            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target).map(|index| {
                    (
                        app_state.workspaces[index].id.clone(),
                        app_state.workspaces[index].split_container.clone(),
                    )
                })
            };
            let Some((ws_id, split_container)) = resolved else {
                let _ = reply.send(Err(BridgeError::not_found("workspace not found")));
                return;
            };

            let Some(first_widget) = pane::pane_widget_for_workspace(&ws_id, first_id) else {
                let _ = reply.send(Err(BridgeError::not_found("pane not found")));
                return;
            };
            let Some(second_widget) = pane::pane_widget_for_workspace(&ws_id, second_id) else {
                let _ = reply.send(Err(BridgeError::not_found("pane not found")));
                return;
            };

            if first_id != second_id && !split_container.swap(&first_widget, &second_widget) {
                let _ = reply.send(Err(BridgeError::not_found("pane not found")));
                return;
            }
            request_session_save(state);

            let state_for_reply = state.clone();
            split_container.after_pending_rebuild(move || {
                let payload = {
                    let app_state = state_for_reply.borrow();
                    app_state
                        .workspaces
                        .iter()
                        .find(|workspace| workspace.id == ws_id)
                        .map(|workspace| pane_list_payload(&state_for_reply, workspace))
                };
                let _ = reply
                    .send(payload.ok_or_else(|| BridgeError::not_found("workspace not found")));
            });
        }
        ControlCommand::BreakPane {
            target,
            pane_hint,
            surface_hint,
            reply,
        } => {
            let (source_pane, tabs_to_move) = if surface_hint.is_some() {
                let (index, surface) =
                    match control_request_target(state, &target, surface_hint.as_deref(), false) {
                        Ok(resolved) => resolved,
                        Err(error) => {
                            let _ = reply.send(Err(error.bridge_error("surface not found")));
                            return;
                        }
                    };
                let Some((pane_widget, _, tab_id)) = control_surface_target(state, index, surface)
                else {
                    let _ = reply.send(Err(BridgeError::not_found("surface not found")));
                    return;
                };
                let is_single_pane = state.borrow().workspaces[index]
                    .split_container
                    .is_single_pane();
                if is_single_pane && pane::tab_count_in_pane(&pane_widget) <= 1 {
                    let _ = reply.send(Err(BridgeError::conflict(
                        "cannot break the only surface in a workspace",
                    )));
                    return;
                }
                (pane_widget, vec![tab_id])
            } else {
                let Some(index) = workspace_index_for_target(&state.borrow(), &target) else {
                    let _ = reply.send(Err(BridgeError::not_found("workspace not found")));
                    return;
                };
                let Some((pane_widget, _)) =
                    control_pane_target(state, index, pane_hint.as_deref())
                else {
                    let _ = reply.send(Err(BridgeError::not_found("pane not found")));
                    return;
                };
                let is_single_pane = state.borrow().workspaces[index]
                    .split_container
                    .is_single_pane();
                if is_single_pane {
                    if pane::tab_count_in_pane(&pane_widget) <= 1 {
                        let _ = reply.send(Err(BridgeError::conflict(
                            "cannot break the only surface in a workspace",
                        )));
                        return;
                    }
                    let Some(active_tab) = pane::active_tab_in_pane(&pane_widget) else {
                        let _ = reply.send(Err(BridgeError::not_found("surface not found")));
                        return;
                    };
                    (pane_widget, vec![active_tab])
                } else {
                    let tab_ids = pane::tab_ids_in_pane(&pane_widget);
                    if tab_ids.is_empty() {
                        let _ = reply.send(Err(BridgeError::not_found("surface not found")));
                        return;
                    }
                    (pane_widget, tab_ids)
                }
            };

            let source_ws = {
                let app_state = state.borrow();
                app_state
                    .workspace_for_pane_widget(&source_pane)
                    .map(|ws| (ws.id.clone(), ws.split_container.clone()))
            };
            match break_tabs_into_new_workspace(state, &source_pane, &tabs_to_move) {
                Ok((dest_split_container, payload)) => {
                    let source_split_container = source_ws.and_then(|(id, container)| {
                        state
                            .borrow()
                            .workspaces
                            .iter()
                            .any(|ws| ws.id == id)
                            .then_some(container)
                    });
                    after_containers_rebuilt(
                        source_split_container,
                        dest_split_container,
                        move || {
                            let _ = reply.send(Ok(payload));
                        },
                    );
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            }
        }
        ControlCommand::JoinPane {
            target,
            source_pane_id,
            source_surface_id,
            target_pane_id,
            reply,
        } => {
            let Some(dest_pane_id) = parse_pane_handle(&target_pane_id) else {
                let _ = reply.send(Err(BridgeError::invalid_params(
                    "pane.join requires a valid target_pane_id",
                )));
                return;
            };
            let Some(preferred_index) = workspace_index_for_target(&state.borrow(), &target) else {
                let _ = reply.send(Err(BridgeError::not_found("workspace not found")));
                return;
            };
            let preferred_ws_id = state.borrow().workspaces[preferred_index].id.clone();
            let (dest_pane_widget, dest_split_container) = if let Some(widget) =
                pane::pane_widget_for_workspace(&preferred_ws_id, dest_pane_id)
            {
                let container = state.borrow().workspaces[preferred_index]
                    .split_container
                    .clone();
                (widget, container)
            } else if matches!(target, WorkspaceTarget::Active) {
                let Some(widget) = pane::find_pane_widget_by_id(dest_pane_id) else {
                    let _ = reply.send(Err(BridgeError::not_found("target pane not found")));
                    return;
                };
                let container = {
                    let app_state = state.borrow();
                    app_state
                        .workspace_for_pane_widget(&widget)
                        .map(|ws| ws.split_container.clone())
                };
                let Some(container) = container else {
                    let _ = reply.send(Err(BridgeError::not_found("target pane not found")));
                    return;
                };
                (widget, container)
            } else {
                let _ = reply.send(Err(BridgeError::not_found("target pane not found")));
                return;
            };

            let (source_pane_widget, src_pane_id) =
                if let Some(raw_pane) = source_pane_id.as_deref() {
                    let Some(parsed) = parse_pane_handle(raw_pane) else {
                        let _ = reply.send(Err(BridgeError::invalid_params(
                            "pane.join requires a valid source pane_id",
                        )));
                        return;
                    };
                    let found =
                        pane::pane_widget_for_workspace(&preferred_ws_id, parsed).or_else(|| {
                            matches!(target, WorkspaceTarget::Active)
                                .then(|| pane::find_pane_widget_by_id(parsed))
                                .flatten()
                        });
                    let Some(widget) = found else {
                        let _ = reply.send(Err(BridgeError::not_found("source pane not found")));
                        return;
                    };
                    (widget, parsed)
                } else if let Some(surface_hint) = source_surface_id.as_deref() {
                    let (index, surface) =
                        match control_request_target(state, &target, Some(surface_hint), false) {
                            Ok(resolved) => resolved,
                            Err(error) => {
                                let _ = reply.send(Err(error.bridge_error("surface not found")));
                                return;
                            }
                        };
                    let Some((widget, pane_id, _)) = control_surface_target(state, index, surface)
                    else {
                        let _ = reply.send(Err(BridgeError::not_found("surface not found")));
                        return;
                    };
                    (widget, pane_id)
                } else {
                    let Some((widget, pane_id)) = control_pane_target(state, preferred_index, None)
                    else {
                        let _ = reply.send(Err(BridgeError::not_found("pane not found")));
                        return;
                    };
                    (widget, pane_id)
                };

            if src_pane_id == dest_pane_id {
                let _ = reply.send(Err(BridgeError::conflict("cannot join pane into itself")));
                return;
            }

            let tab_ids = pane::tab_ids_in_pane(&source_pane_widget);
            if tab_ids.is_empty() {
                let _ = reply.send(Err(BridgeError::not_found("source pane has no surfaces")));
                return;
            }
            let source_ws = {
                let app_state = state.borrow();
                app_state
                    .workspace_for_pane_widget(&source_pane_widget)
                    .map(|ws| (ws.id.clone(), ws.split_container.clone()))
            };
            let _ =
                pane::move_tabs_preserving_active(&source_pane_widget, &tab_ids, &dest_pane_widget);
            request_session_save(state);

            let source_split_container = source_ws.and_then(|(id, container)| {
                state
                    .borrow()
                    .workspaces
                    .iter()
                    .any(|ws| ws.id == id)
                    .then_some(container)
            });
            let response = serde_json::json!({
                "pane_id": dest_pane_id.to_string(),
                "pane_ref": pane_ref(dest_pane_id),
                "ok": true,
            });
            after_containers_rebuilt(source_split_container, dest_split_container, move || {
                let _ = reply.send(Ok(response));
            });
        }
        ControlCommand::LastPane { target, reply } => {
            let Some(index) = workspace_index_for_target(&state.borrow(), &target) else {
                let _ = reply.send(Err(BridgeError::not_found("workspace not found")));
                return;
            };
            let ws_id = state.borrow().workspaces[index].id.clone();
            let fallback_focused = focused_ids_for_workspace(state, &ws_id).0;
            let (current_focused, target_pane_id) = {
                let app_state = state.borrow();
                resolve_last_pane_target(
                    &app_state.current_pane_by_workspace,
                    &app_state.last_pane_by_workspace,
                    &ws_id,
                    fallback_focused,
                )
            };
            let Some(pane_id) = target_pane_id else {
                let _ = reply.send(Err(BridgeError::not_found("last pane not found")));
                return;
            };
            let Some(pane_widget) = pane::pane_widget_for_workspace(&ws_id, pane_id) else {
                let _ = reply.send(Err(BridgeError::not_found("last pane not found")));
                return;
            };
            let Some(tab_id) = pane::active_tab_in_pane(&pane_widget) else {
                let _ = reply.send(Err(BridgeError::not_found("last pane not found")));
                return;
            };
            note_workspace_pane_focus_with_seed(
                &mut state.borrow_mut(),
                &ws_id,
                pane_id,
                current_focused,
            );
            focus_control_surface(state, index, &pane_widget, &tab_id);
            let _ = reply.send(Ok(serde_json::json!({
                "pane_id": pane_id.to_string(),
                "pane_ref": pane_ref(pane_id),
                "ok": true,
            })));
        }
        ControlCommand::ResizePane {
            target,
            pane_id,
            direction,
            amount,
            reply,
        } => {
            let Some(parsed_pane_id) = parse_pane_handle(&pane_id) else {
                let _ = reply.send(Err(BridgeError::invalid_params(
                    "pane.resize requires a valid pane_id",
                )));
                return;
            };
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target).map(|index| {
                    (
                        app_state.workspaces[index].id.clone(),
                        app_state.workspaces[index].split_container.clone(),
                    )
                })
            };
            let Some((ws_id, split_container)) = resolved else {
                let _ = reply.send(Err(BridgeError::not_found("workspace not found")));
                return;
            };
            let Some(pane_widget) = pane::pane_widget_for_workspace(&ws_id, parsed_pane_id) else {
                let _ = reply.send(Err(BridgeError::not_found("pane not found")));
                return;
            };
            let (axis, signed_amount, dir_label) = match direction {
                BridgePaneCreateDirection::Left => {
                    (gtk::Orientation::Horizontal, -(amount as f64), "left")
                }
                BridgePaneCreateDirection::Right => {
                    (gtk::Orientation::Horizontal, amount as f64, "right")
                }
                BridgePaneCreateDirection::Up => {
                    (gtk::Orientation::Vertical, -(amount as f64), "up")
                }
                BridgePaneCreateDirection::Down => {
                    (gtk::Orientation::Vertical, amount as f64, "down")
                }
            };
            let (frame_width, frame_height) =
                match split_container.resize_pane(&pane_widget, axis, signed_amount) {
                    Some(outcome) => {
                        if outcome.changed {
                            request_session_save(state);
                        }
                        (outcome.width, outcome.height)
                    }
                    None => (pane_widget.width(), pane_widget.height()),
                };
            let _ = reply.send(Ok(serde_json::json!({
                "pane_id": parsed_pane_id.to_string(),
                "pane_ref": pane_ref(parsed_pane_id),
                "direction": dir_label,
                "amount": amount,
                "frame": {
                    "width": frame_width,
                    "height": frame_height,
                },
                "ok": true,
            })));
        }
        ControlCommand::ClearSurfaceHistory {
            target,
            surface_hint,
            reply,
        } => {
            let (index, surface) =
                match control_request_target(state, &target, surface_hint.as_deref(), true) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(error.bridge_error("terminal surface not found")));
                        return;
                    }
                };
            let Some((mut payload, handle)) = control_terminal_target(state, index, surface) else {
                let _ = reply.send(Err(BridgeError::not_found("terminal surface not found")));
                return;
            };
            let _ = handle.perform_binding_action("clear_screen");
            if let Some(map) = payload.as_object_mut() {
                map.insert("ok".to_string(), serde_json::Value::Bool(true));
            }
            let _ = reply.send(Ok(payload));
        }
        ControlCommand::BrowserOpenSplit {
            target,
            surface_hint,
            url,
            reply,
        } => {
            let resolved = match resolve_pane_create_target(
                state,
                &target,
                surface_hint.as_deref(),
                None,
                PaneCreateDirection::Right,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    let _ = reply.send(Err(pane_create_target_error(error)));
                    return;
                }
            };
            let split_container = {
                let app_state = state.borrow();
                app_state
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id == resolved.workspace_id)
                    .map(|workspace| workspace.split_container.clone())
            };
            let Some(split_container) = split_container else {
                let _ = reply.send(Err(BridgeError::not_found("workspace not found")));
                return;
            };

            let effective_url = url.unwrap_or_else(|| {
                let tab_hint =
                    surface_hint.or_else(|| pane::active_tab_in_pane(&resolved.pane_widget));
                pane::browser_target_for_surface(&resolved.pane_widget, tab_hint.as_deref())
                    .and_then(|(_, _, browser)| browser.current_uri())
                    .filter(|uri| !uri.is_empty())
                    .unwrap_or_else(|| "about:blank".to_string())
            });

            let (created_split, dest_pane) = if let Some(right_pane) =
                pane_in_direction(state, &resolved.pane_widget, Direction::Right)
            {
                pane::add_browser_tab_to_pane_with_uri(&right_pane, Some(&effective_url));
                request_session_save(state);
                (false, right_pane)
            } else {
                let Some(new_pane) = split_pane(
                    state,
                    &resolved.workspace_id,
                    &resolved.pane_widget,
                    gtk::Orientation::Horizontal,
                    SplitPaneOptions {
                        initial_state: Some(PaneState::browser_only(Some(&effective_url))),
                        skip_default_tab: false,
                        inherit_active_directory: false,
                        new_pane_first: false,
                        persist: true,
                        suppress_initial_autostart: true,
                    },
                ) else {
                    let _ = reply.send(Err(BridgeError::invalid_params(
                        "not enough room to split pane",
                    )));
                    return;
                };
                (true, new_pane)
            };

            let Some(surface) = pane::active_surface_summary(&dest_pane) else {
                let _ = reply.send(Err(BridgeError::internal(
                    "browser.open_split did not produce a surface",
                )));
                return;
            };
            let response = serde_json::json!({
                "workspace_id": resolved.workspace_id,
                "workspace_ref": workspace_ref(&resolved.workspace_id),
                "surface_id": surface.surface_id,
                "surface_ref": surface_ref(&surface.surface_id),
                "pane_id": surface.pane_id.to_string(),
                "pane_ref": pane_ref(surface.pane_id),
                "target_pane_id": surface.pane_id.to_string(),
                "created_split": created_split,
                "browser": {
                    "open": true,
                    "url": effective_url,
                    "title": surface.title,
                },
                "ok": true,
            });
            split_container.after_pending_rebuild(move || {
                let _ = reply.send(Ok(response));
            });
        }
        ControlCommand::BrowserAction {
            target,
            surface_hint,
            action,
            reply,
        } => {
            let (index, surface) =
                match control_request_target(state, &target, surface_hint.as_deref(), false) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(error.bridge_error("browser surface not found")));
                        return;
                    }
                };
            let Some((mut payload, pane_widget, tab_hint, title, browser_target)) =
                control_browser_target(state, index, surface)
            else {
                let _ = reply.send(Err(BridgeError::not_found("browser surface not found")));
                return;
            };

            match action {
                crate::control_bridge::BrowserControlAction::Navigate { url } => {
                    let Some((_, updated_title)) =
                        pane::navigate_browser_surface(&pane_widget, tab_hint.as_deref(), &url)
                    else {
                        let _ =
                            reply.send(Err(BridgeError::not_found("browser surface not found")));
                        return;
                    };
                    request_session_save(state);
                    if let Some(map) = payload.as_object_mut() {
                        map.insert(
                            "browser".to_string(),
                            serde_json::json!({
                                "open": true,
                                "url": url,
                                "title": updated_title,
                            }),
                        );
                        map.insert("url".to_string(), serde_json::Value::String(url));
                        map.insert("ok".to_string(), serde_json::Value::Bool(true));
                    }
                    let _ = reply.send(Ok(payload));
                }
                crate::control_bridge::BrowserControlAction::GetUrl => {
                    let current_url = browser_target
                        .current_uri()
                        .unwrap_or_else(|| "about:blank".to_string());
                    if let Some(map) = payload.as_object_mut() {
                        map.insert("url".to_string(), serde_json::Value::String(current_url));
                        map.insert("title".to_string(), serde_json::Value::String(title));
                        map.insert("ok".to_string(), serde_json::Value::Bool(true));
                    }
                    let _ = reply.send(Ok(payload));
                }
                crate::control_bridge::BrowserControlAction::Back => {
                    let _ = browser_target.go_back();
                    request_session_save(state);
                    let current_url = browser_target
                        .current_uri()
                        .unwrap_or_else(|| "about:blank".to_string());
                    if let Some(map) = payload.as_object_mut() {
                        map.insert("url".to_string(), serde_json::Value::String(current_url));
                        map.insert("ok".to_string(), serde_json::Value::Bool(true));
                    }
                    let _ = reply.send(Ok(payload));
                }
                crate::control_bridge::BrowserControlAction::Forward => {
                    let _ = browser_target.go_forward();
                    request_session_save(state);
                    let current_url = browser_target
                        .current_uri()
                        .unwrap_or_else(|| "about:blank".to_string());
                    if let Some(map) = payload.as_object_mut() {
                        map.insert("url".to_string(), serde_json::Value::String(current_url));
                        map.insert("ok".to_string(), serde_json::Value::Bool(true));
                    }
                    let _ = reply.send(Ok(payload));
                }
                crate::control_bridge::BrowserControlAction::Reload => {
                    let _ = browser_target.reload();
                    let current_url = browser_target
                        .current_uri()
                        .unwrap_or_else(|| "about:blank".to_string());
                    if let Some(map) = payload.as_object_mut() {
                        map.insert("url".to_string(), serde_json::Value::String(current_url));
                        map.insert("ok".to_string(), serde_json::Value::Bool(true));
                    }
                    let _ = reply.send(Ok(payload));
                }
            }
        }
    }
}

fn connect_ssh_target(
    state: &State,
    target: crate::ssh_hosts::SshTarget,
    persistence: Option<bool>,
) {
    let connection = persistence
        .map(|reconnect| crate::ssh_session::SshConnection::new(target.clone(), reconnect));
    let name = format!("SSH: {}", target.destination());
    let context = GuiHookContext {
        workspace_name: Some(name.clone()),
        command: Some(
            connection
                .as_ref()
                .map_or_else(|| target.command(), |connection| connection.command()),
        ),
        ..GuiHookContext::default()
    };
    if !gui_hooks::run_gui_hook(state, GuiHookEvent::OnWorkspaceCreate, &context) {
        return;
    }
    let workspace = WorkspaceState {
        id: None,
        name,
        favorite: false,
        cwd: None,
        folder_path: None,
        autostart_command: None,
        color: None,
        group_id: None,
        layout: LayoutNodeState::Pane(
            connection
                .clone()
                .map(PaneState::ssh)
                .unwrap_or_else(|| PaneState::fallback(None)),
        ),
    };
    add_workspace_with_initial_command(
        state,
        &workspace,
        connection.is_none().then(|| target.command()),
    );
    request_session_save(state);
    gui_hooks::notify_workspace_created(state, context);
}

fn add_workspace_from_state(state: &State, workspace: &WorkspaceState) {
    add_workspace_with_initial_command_mode(state, workspace, None, true);
}

fn add_restored_workspace_from_state(state: &State, workspace: &WorkspaceState) {
    add_workspace_with_initial_command_mode(state, workspace, None, false);
}

fn add_workspace_with_initial_command(
    state: &State,
    workspace: &WorkspaceState,
    initial_command: Option<String>,
) {
    add_workspace_with_initial_command_mode(state, workspace, initial_command, true);
}

fn add_workspace_with_initial_command_mode(
    state: &State,
    workspace: &WorkspaceState,
    initial_command: Option<String>,
    activate: bool,
) {
    let shortcuts = {
        let s = state.borrow();
        s.shortcuts.clone()
    };
    let (stack, sidebar_list, indicator_box) = {
        let s = state.borrow();
        (
            s.stack.clone(),
            s.sidebar_list.clone(),
            s.indicator_box.clone(),
        )
    };
    let id = workspace
        .id
        .as_deref()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let stack_name = format!("ws-{id}");
    let working_dir = workspace
        .folder_path
        .as_deref()
        .or(workspace.cwd.as_deref());
    let autostart_command = Rc::new(RefCell::new(workspace.autostart_command.clone()));
    let (root, split_container) = if let Some(command) = initial_command {
        let pane = create_pane_for_workspace(
            state,
            &shortcuts,
            &id,
            working_dir,
            autostart_command.clone(),
            PaneCreationOptions {
                initial_state: None,
                skip_default_tab: false,
                suppress_initial_autostart: true,
                initial_command: Some(command),
            },
        );
        let container = SplitTreeContainer::new(state, pane.upcast());
        (
            container.widget().clone().upcast::<gtk::Widget>(),
            container,
        )
    } else {
        build_workspace_root(
            state,
            &shortcuts,
            &id,
            working_dir,
            &autostart_command,
            &workspace.layout,
        )
    };
    stack.add_named(&root, Some(&stack_name));

    let show_workspace_path = state
        .borrow()
        .config
        .borrow()
        .appearance
        .show_workspace_path;
    let (row, name_label, favorite_button, notify_dot, notify_label, path_label, close_button) =
        build_sidebar_row(
            &workspace.name,
            workspace.folder_path.as_deref(),
            show_workspace_path,
        );
    sidebar_list.append(&row);
    install_workspace_row_interactions(state, &id, &row, &favorite_button);
    // Wire close button
    {
        let state = state.clone();
        let ws_id = id.clone();
        close_button.connect_clicked(move |_| {
            close_workspace_from_gui(&state, &ws_id);
        });
    }

    let (indicator_button, indicator_unread_dot) = build_workspace_indicator(&workspace.name);
    indicator_box.append(&indicator_button);

    // Wire indicator pill click to switch workspace
    {
        let state = state.clone();
        let ws_id = id.clone();
        indicator_button.connect_clicked(move |_| {
            let (idx, row, sidebar_list) = {
                let s = state.borrow();
                let Some(idx) = s.workspaces.iter().position(|w| w.id == ws_id) else {
                    return;
                };
                (
                    idx,
                    s.workspaces[idx].sidebar_row.clone(),
                    s.sidebar_list.clone(),
                )
            };
            switch_workspace(&state, idx);
            select_sidebar_row_silently(&state, &sidebar_list, &row);
        });
    }

    let cwd: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(workspace.cwd.clone()));
    let ws = Workspace {
        id,
        name: workspace.name.clone(),
        root,
        split_container,
        sidebar_row: row.clone(),
        name_label,
        favorite_button,
        notify_dot,
        notify_label,
        unread: false,
        manual_unread: false,
        unread_visual: Cell::new(None),
        color: workspace.color,
        cwd,
        folder_path: workspace.folder_path.clone(),
        autostart_command,
        path_label,
        indicator_button,
        indicator_unread_dot,
    };

    if workspace.favorite {
        set_workspace_favorite_visual(&ws, true);
    }
    set_workspace_color_visual(&ws);

    {
        let mut s = state.borrow_mut();
        if activate {
            if let Some(prev_id) = s
                .workspaces
                .get(s.active_idx)
                .map(|existing| existing.id.clone())
                .filter(|prev| prev != &ws.id)
            {
                s.last_workspace_id = Some(prev_id);
            }
        }
        s.sidebar.push_workspace(ws.id.clone(), workspace.favorite);
        s.workspaces.push(ws);
        if activate {
            s.active_idx = s.workspaces.len() - 1;
            sync_indicator_active_state(&s);
        }
    }

    if activate {
        stack.set_visible_child_name(&stack_name);
        select_sidebar_row_silently(state, &sidebar_list, &row);
        // The new workspace is already active, so the selection does not switch
        // and a collapsed group still shows the one left behind.
        sidebar_groups::sync_row_visibility(state);
        // Ensure the new pill's visibility honors the show_workspace_indicators
        // preference, and that pane/sidebar placement is up to date.
        apply_top_bar_mode(state);
    }
}

/// Create a PaneWidget wired up with callbacks for a specific workspace.
pub(crate) struct PaneCreationOptions<'a> {
    pub(crate) initial_state: Option<&'a PaneState>,
    pub(crate) skip_default_tab: bool,
    pub(crate) suppress_initial_autostart: bool,
    pub(crate) initial_command: Option<String>,
}

pub(crate) fn create_pane_for_workspace(
    state: &State,
    shortcuts: &Rc<ResolvedShortcutConfig>,
    ws_id: &str,
    working_directory: Option<&str>,
    autostart_command: Rc<RefCell<Option<String>>>,
    options: PaneCreationOptions<'_>,
) -> gtk::Box {
    let state_for_split = state.clone();
    let state_for_close = state.clone();
    let state_for_bell = state.clone();
    let state_for_desktop_notification = state.clone();
    let state_for_open_url = state.clone();
    let state_for_keybinds = state.clone();
    let state_for_pwd = state.clone();
    let state_for_empty = state.clone();
    let state_for_unread = state.clone();
    let state_for_visibility = state.clone();
    let ws_id_split = ws_id.to_string();
    let ws_id_close = ws_id.to_string();
    let ws_id_bell = ws_id.to_string();
    let ws_id_desktop_notification = ws_id.to_string();
    let ws_id_open_url = ws_id.to_string();
    let ws_id_pwd = ws_id.to_string();
    let ws_id_empty = ws_id.to_string();
    let ws_id_unread = ws_id.to_string();
    let ws_id_visibility = ws_id.to_string();
    let state_for_split_with_tab = state.clone();
    let state_for_config = state.clone();
    let ws_id_split_with_tab = ws_id.to_string();
    let ws_id_for_env = ws_id.to_string();
    let control_socket_path = state.borrow().control_socket_path();

    let callbacks = Rc::new(PaneCallbacks {
        workspace_id: ws_id.to_string(),
        autostart_command,
        suppress_next_autostart: Cell::new(options.suppress_initial_autostart),
        initial_command: RefCell::new(options.initial_command),
        on_split: Box::new(move |pane_widget, orientation| {
            split_pane(
                &state_for_split,
                &ws_id_split,
                pane_widget,
                orientation,
                SplitPaneOptions {
                    initial_state: None,
                    skip_default_tab: false,
                    inherit_active_directory: true,
                    new_pane_first: false,
                    persist: true,
                    suppress_initial_autostart: false,
                },
            );
        }),
        on_close_pane: Box::new(move |pane_widget| {
            remove_pane_internal(&state_for_close, &ws_id_close, pane_widget, true);
        }),
        on_bell: Box::new(move |source_focused: bool, pane_id: u32, tab_id: &str| {
            // Defer to avoid RefCell borrow conflicts — bell can fire during state mutation
            let state = state_for_bell.clone();
            let ws_id = ws_id_bell.clone();
            let tab_id = tab_id.to_string();
            let target = DesktopNotificationTarget {
                workspace_id: ws_id.clone(),
                pane_id: Some(pane_id),
                tab_id: Some(tab_id),
            };
            glib::idle_add_local_once(move || {
                if let Some(request) = mark_workspace_unread(&state, &ws_id, source_focused, target)
                {
                    show_desktop_notification(&state, request);
                }
            });
        }),
        on_desktop_notification: Box::new(
            move |title: &str, body: &str, source_focused: bool, pane_id: u32, tab_id: &str| {
                let state = state_for_desktop_notification.clone();
                let ws_id = ws_id_desktop_notification.clone();
                let tab_id = tab_id.to_string();
                let target = DesktopNotificationTarget {
                    workspace_id: ws_id.clone(),
                    pane_id: Some(pane_id),
                    tab_id: Some(tab_id),
                };
                let message = workspace_notification_message(title, body);
                glib::idle_add_local_once(move || {
                    if let Some(request) = mark_workspace_unread_with_message(
                        &state,
                        &ws_id,
                        &message,
                        source_focused,
                        target,
                    ) {
                        show_desktop_notification(&state, request);
                    }
                });
            },
        ),
        on_open_browser_here: Box::new(move |pane_widget| {
            pane::add_browser_tab_to_pane(pane_widget);
        }),
        on_open_url_in_browser: Box::new(move |pane_widget, url| {
            open_url_in_browser_tab(&state_for_open_url, &ws_id_open_url, pane_widget, url);
        }),
        on_open_keybinds: Box::new(move |anchor| {
            open_keybind_editor_tab(&state_for_keybinds, anchor);
        }),
        current_shortcuts: Box::new({
            let state = state.clone();
            move || {
                let s = state.borrow();
                s.shortcuts.clone()
            }
        }),
        on_capture_shortcut: {
            let state = state.clone();
            Rc::new(move |id, binding| persist_shortcut_binding(&state, id, binding))
        },
        on_pwd_changed: Box::new(move |pwd: &str| {
            let ws_changed = if let Ok(s) = state_for_pwd.try_borrow() {
                if let Some(ws) = s.workspaces.iter().find(|w| w.id == ws_id_pwd) {
                    let mut current = ws.cwd.borrow_mut();
                    if current.as_deref() == Some(pwd) {
                        false
                    } else {
                        *current = Some(pwd.to_string());
                        true
                    }
                } else {
                    false
                }
            } else {
                let state = state_for_pwd.clone();
                let ws_id = ws_id_pwd.clone();
                let pwd = pwd.to_string();
                glib::idle_add_local_once(move || {
                    let changed = {
                        let s = state.borrow();
                        if let Some(ws) = s.workspaces.iter().find(|w| w.id == ws_id) {
                            let mut current = ws.cwd.borrow_mut();
                            if current.as_deref() != Some(pwd.as_str()) {
                                *current = Some(pwd);
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if changed {
                        request_session_save(&state);
                    }
                });
                false
            };
            if ws_changed {
                request_session_save(&state_for_pwd);
            }
        }),
        on_empty: Box::new(move |pane_widget, reason| {
            if should_keep_workspace_open_for_empty_pane(&state_for_empty, &ws_id_empty, reason) {
                request_session_save(&state_for_empty);
                return;
            }
            let persist = matches!(
                reason,
                pane::PaneEmptyReason::ClosedLastTerminal | pane::PaneEmptyReason::ClosedLastTab
            );
            remove_pane_internal(&state_for_empty, &ws_id_empty, pane_widget, persist);
        }),
        on_state_changed: Box::new({
            let state = state.clone();
            move || request_session_save(&state)
        }),
        on_unread_changed: Box::new(move || {
            sync_workspace_unread(&state_for_unread, &ws_id_unread);
        }),
        on_terminal_exited: Box::new({
            let state = state.clone();
            let ws_id = ws_id.to_string();
            move |pane_id: u32, tab_id: &str, message: &str, failed: bool| {
                let state = state.clone();
                let ws_id = ws_id.clone();
                let message = message.to_string();
                let target = DesktopNotificationTarget {
                    workspace_id: ws_id.clone(),
                    pane_id: Some(pane_id),
                    tab_id: Some(tab_id.to_string()),
                };
                // Marks the tab and project unread with the exit message. Only
                // a failure also raises a desktop notification (when enabled);
                // a clean exit is explained by the sidebar row alone.
                let tab_id = tab_id.to_string();
                glib::idle_add_local_once(move || {
                    // The user may have opened the tab since it exited.
                    let shown = {
                        let s = state.borrow();
                        s.window.is_active()
                            && s.active_workspace().is_some_and(|workspace| {
                                workspace.id == ws_id
                                    && pane::tab_is_visible_in_workspace(
                                        &ws_id,
                                        &workspace.root,
                                        pane_id,
                                        &tab_id,
                                    )
                            })
                    };
                    let request =
                        mark_workspace_unread_with_message(&state, &ws_id, &message, shown, target);
                    if let Some(request) = request.filter(|_| failed) {
                        show_desktop_notification(&state, request);
                    }
                });
            }
        }),
        is_pane_visible: Box::new(move |pane_widget| {
            let s = state_for_visibility.borrow();
            s.window.is_active()
                && s.active_workspace().is_some_and(|workspace| {
                    workspace.id == ws_id_visibility
                        && split_tree::is_visible_within_root(pane_widget, &workspace.root)
                })
        }),
        on_split_with_tab: Box::new(
            move |source_pane, target_pane, orientation, tab_id, new_pane_first| {
                handle_split_with_tab(
                    &state_for_split_with_tab,
                    &ws_id_split_with_tab,
                    source_pane,
                    target_pane,
                    orientation,
                    &tab_id,
                    new_pane_first,
                );
            },
        ),
        can_promote_tab_to_workspace: Box::new({
            let state = state.clone();
            move |pane_widget, tab_id| can_promote_tab_to_workspace(&state, pane_widget, tab_id)
        }),
        on_promote_tab_to_workspace: Box::new({
            let state = state.clone();
            move |pane_widget, tab_id| {
                promote_tab_to_workspace(&state, pane_widget, tab_id, None);
            }
        }),
        current_config: Box::new(move || {
            let s = state_for_config.borrow();
            s.config.clone()
        }),
        workspace_for_pane: Box::new(move |_pane_widget| Some(ws_id_for_env.clone())),
        control_socket_path,
    });

    pane::create_pane(
        callbacks,
        shortcuts.clone(),
        working_directory,
        options.initial_state,
        options.skip_default_tab,
    )
}

fn close_workspace(state: &State) {
    let id = {
        let s = state.borrow();
        s.active_workspace().map(|w| w.id.clone())
    };
    if let Some(id) = id {
        close_workspace_from_gui(state, &id);
    }
}

/// Close a workspace the user asked to delete, after its GUI hook.
fn close_workspace_from_gui(state: &State, id: &str) {
    let context = gui_hooks::workspace_hook_context(state, id);
    if gui_hooks::run_gui_hook(state, GuiHookEvent::OnWorkspaceDelete, &context) {
        close_workspace_by_id(state, id);
        gui_hooks::notify_gui_hook(state, GuiHookEvent::AfterWorkspaceDelete, &context);
    }
}

fn close_workspace_by_id(state: &State, id: &str) {
    close_workspace_by_id_internal(state, id, true, None);
}

fn close_workspace_by_id_internal(
    state: &State,
    id: &str,
    persist: bool,
    preferred_active_workspace_id: Option<&str>,
) {
    let split_container = {
        let s = state.borrow();
        s.workspaces
            .iter()
            .find(|workspace| workspace.id == id)
            .map(|workspace| workspace.split_container.clone())
    };
    let Some(split_container) = split_container else {
        return;
    };

    let mut s = state.borrow_mut();
    let Some(idx) = s.workspaces.iter().position(|workspace| workspace.id == id) else {
        return;
    };
    let previous_active_workspace_id = s.active_workspace().map(|workspace| workspace.id.clone());
    // Closing the active workspace activates its sidebar neighbour, skipping
    // rows hidden in collapsed groups.
    let desired_active_workspace_id = preferred_active_workspace_id
        .map(ToOwned::to_owned)
        .or_else(|| previous_active_workspace_id.clone())
        .filter(|desired| desired != id)
        .or_else(|| s.sidebar.workspace_to_activate_after(id));

    let ws = s.workspaces.remove(idx);
    s.sidebar.remove_workspace(id);
    if s.last_workspace_id.as_deref() == Some(id) {
        s.last_workspace_id = None;
    }
    s.current_pane_by_workspace.remove(id);
    s.last_pane_by_workspace.remove(id);
    let sidebar_list = s.sidebar_list.clone();
    let indicator_box = s.indicator_box.clone();

    if s.workspaces.is_empty() {
        s.active_idx = 0;
        drop(s);
        sidebar_list.remove(&ws.sidebar_row);
        indicator_box.remove(&ws.indicator_button);
        sidebar_groups::sync_sidebar(state);
        split_container.retire_panes();
        crate::terminal::remove_from_stack_after_repaint(&ws.root);
        apply_top_bar_mode(state);
        if persist {
            request_session_save(state);
        }
        return;
    }

    let remaining_workspace_ids: Vec<&str> = s
        .workspaces
        .iter()
        .map(|workspace| workspace.id.as_str())
        .collect();
    let new_idx = next_active_workspace_index(
        &remaining_workspace_ids,
        desired_active_workspace_id.as_deref(),
        idx,
    );
    s.active_idx = new_idx;
    sync_indicator_active_state(&s);

    let stack = s.stack.clone();
    let new_workspace_id = s.workspaces[new_idx].id.clone();
    let stack_name = format!("ws-{new_workspace_id}");
    let row = s.workspaces[new_idx].sidebar_row.clone();
    drop(s);

    sidebar_list.remove(&ws.sidebar_row);
    indicator_box.remove(&ws.indicator_button);

    // Show the new active workspace before hiding the old one: GtkStack maps
    // its first child the instant the visible child is hidden, so showing
    // the replacement first keeps that first child from flashing on screen
    // (see `terminal::detach_after_repaint`). The switch unmaps the old root,
    // and the crossing event it sends to the terminal under the pointer reads
    // the state, so it runs without the borrow.
    stack.set_visible_child_name(&stack_name);
    // The switch moves the focus into the new workspace when the old one had
    // it, so the old one is retired only now: retiring unsets a focus inside
    // it (see `terminal::unset_focus_within`).
    split_container.retire_panes();
    crate::terminal::remove_from_stack_after_repaint(&ws.root);
    if previous_active_workspace_id.as_deref() != Some(new_workspace_id.as_str()) {
        clear_visible_tab_unread(state, &new_workspace_id);
    }
    select_sidebar_row_silently(state, &sidebar_list, &row);
    // Refresh group counts, and show the new active row if it is collapsed.
    sidebar_groups::sync_sidebar(state);
    apply_top_bar_mode(state);
    if persist {
        request_session_save(state);
    }
}

/// Spread restored process creation across main-loop iterations.
const EAGER_RESTORE_STEP_MS: u64 = 90;

/// Start restored terminals without selecting their workspace or tab.
/// Set `LIMUX_EAGER_RESTORE=0` to opt out.
fn schedule_startup_eager_restore(state: &State) {
    if matches!(std::env::var("LIMUX_EAGER_RESTORE").as_deref(), Ok("0")) {
        eprintln!("limux: startup eager restore disabled via LIMUX_EAGER_RESTORE=0");
        return;
    }

    let state = state.clone();
    // Let the initial workspace finish its first frame before starting agents.
    glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
        run_startup_eager_restore(&state);
    });
}

fn run_startup_eager_restore(state: &State) {
    let mut tabs = {
        let app_state = state.borrow();
        app_state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.split_container.panes())
            .flat_map(|pane| pane::terminal_tabs_in_pane(&pane))
            .filter_map(|(id, handle)| (!handle.health().realized).then_some(id))
            .collect::<Vec<_>>()
            .into_iter()
    };
    let total = tabs.len();
    if total == 0 {
        return;
    }
    eprintln!("limux: startup eager restore sweeping {total} tabs");
    let state = Rc::downgrade(state);
    glib::timeout_add_local(
        std::time::Duration::from_millis(EAGER_RESTORE_STEP_MS),
        move || {
            let Some(state) = state.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !state.borrow().window.is_visible() {
                return glib::ControlFlow::Break;
            }
            let Some(tab_id) = tabs.next() else {
                eprintln!("limux: startup eager restore requested ({total} tabs)");
                return glib::ControlFlow::Break;
            };
            // A queued tab can move or close before its turn. Resolve its current
            // owner directly from the pane registry, then release the state borrow
            // before GTK emits callbacks.
            let terminal = {
                let app_state = state.borrow();
                pane::terminal_handle_by_tab_id_in_workspaces(&tab_id, |ws_id| {
                    app_state
                        .workspaces
                        .iter()
                        .any(|workspace| workspace.id == ws_id)
                })
            };
            if let Some(terminal) = terminal {
                terminal.realize_in_background();
            }
            glib::ControlFlow::Continue
        },
    );
}

/// Sync the sidebar list selection without re-entering `connect_row_selected`
/// when the caller has already updated the active workspace.
pub(super) fn select_sidebar_row_silently(
    state: &State,
    sidebar_list: &gtk::ListBox,
    row: &gtk::ListBoxRow,
) {
    if sidebar_list.selected_row().as_ref() == Some(row) {
        return;
    }
    struct RestoreSuppress<'a> {
        state: &'a State,
        previous: bool,
    }
    impl Drop for RestoreSuppress<'_> {
        fn drop(&mut self) {
            if let Ok(mut app_state) = self.state.try_borrow_mut() {
                app_state.suppress_sidebar_row_selected = self.previous;
            }
        }
    }
    let previous = {
        let mut app_state = state.borrow_mut();
        std::mem::replace(&mut app_state.suppress_sidebar_row_selected, true)
    };
    let _guard = RestoreSuppress { state, previous };
    sidebar_list.select_row(Some(row));
}

/// Select a workspace by index and sync the sidebar selection.
///
/// The sidebar row must be selected too, or the list keeps highlighting whatever
/// was there before and the UI disagrees with itself about which workspace is live.
fn select_workspace_by_index(state: &State, index: usize) {
    let (row, sidebar_list) = {
        let app_state = state.borrow();
        let Some(workspace) = app_state.workspaces.get(index) else {
            return;
        };
        (
            workspace.sidebar_row.clone(),
            app_state.sidebar_list.clone(),
        )
    };
    switch_workspace_with_focus(state, index, false);
    select_sidebar_row_silently(state, &sidebar_list, &row);
}

fn switch_workspace(state: &State, idx: usize) {
    switch_workspace_with_focus(state, idx, true);
}

fn switch_workspace_with_focus(state: &State, idx: usize, focus_entrypoint: bool) {
    let active_workspace_id = {
        let s = state.borrow();
        if idx >= s.workspaces.len() {
            return;
        }
        (idx == s.active_idx).then(|| s.workspaces[idx].id.clone())
    };
    if let Some(workspace_id) = active_workspace_id {
        clear_visible_tab_unread(state, &workspace_id);
        return;
    }

    let (stack, stack_name, focus_root, workspace_id, remembered_pane) = {
        let mut s = state.borrow_mut();
        if let Some(prev_id) = s
            .workspaces
            .get(s.active_idx)
            .map(|workspace| workspace.id.clone())
            .filter(|prev| prev != &s.workspaces[idx].id)
        {
            s.last_workspace_id = Some(prev_id);
        }
        s.active_idx = idx;
        sync_indicator_active_state(&s);
        let stack = s.stack.clone();
        let stack_name = format!("ws-{}", s.workspaces[idx].id);
        let focus_root = s.workspaces[idx].root.clone();
        let workspace_id = s.workspaces[idx].id.clone();
        // Read before the stack switch: GTK may move focus into the new
        // workspace and overwrite this entry.
        let remembered_pane = s.current_pane_by_workspace.get(&workspace_id).copied();

        (stack, stack_name, focus_root, workspace_id, remembered_pane)
    };

    stack.set_visible_child_name(&stack_name);
    clear_visible_tab_unread(state, &workspace_id);
    // A collapsed group shows only its active member.
    sidebar_groups::sync_row_visibility(state);
    if focus_entrypoint {
        glib::idle_add_local_once(move || {
            focus_workspace_remembered_pane(&focus_root, remembered_pane);
        });
    }

    // If the dock toggle is parked on a pane (top-bar off, sidebar closed),
    // move it to the new active workspace's leading pane.
    apply_top_bar_mode(state);
    request_session_save(state);
}

fn cycle_workspace(state: &State, direction: i32) {
    let (new_idx, row, sidebar_list) = {
        let s = state.borrow();
        let len = s.workspaces.len();
        if len <= 1 {
            return;
        }
        let new_idx = ((s.active_idx as i32 + direction).rem_euclid(len as i32)) as usize;
        (
            new_idx,
            s.workspaces[new_idx].sidebar_row.clone(),
            s.sidebar_list.clone(),
        )
    };
    switch_workspace(state, new_idx);
    select_sidebar_row_silently(state, &sidebar_list, &row);
}

/// Return to the pane the user last focused in this workspace (its active tab
/// is kept by the pane), else the workspace's first pane.
fn focus_workspace_remembered_pane(root: &gtk::Widget, pane_id: Option<u32>) {
    let remembered = pane_id
        .and_then(pane::find_pane_widget_by_id)
        .filter(|pane_widget| pane::is_live_pane(pane_widget) && pane_widget.is_ancestor(root));
    if let Some(pane_widget) = remembered {
        if pane::focus_active_tab_in_pane(&pane_widget) {
            return;
        }
    }
    focus_workspace_entrypoint(root);
}

fn focus_workspace_entrypoint(root: &gtk::Widget) {
    let pane = first_leaf_pane(root);
    if !pane::focus_active_tab_in_pane(&pane) {
        if let Some(gl) = find_gl_area(&pane) {
            gl.grab_focus();
        } else if pane.is_focusable() || pane.can_focus() {
            pane.grab_focus();
        } else {
            pane.child_focus(gtk::DirectionType::TabForward);
        }
    }
}

fn schedule_focus_restore_if_idle(
    state: &State,
    window: &gtk::Window,
    target: Option<FocusRestoreTarget>,
) {
    let state = state.clone();
    let window = window.clone();
    glib::idle_add_local_once(move || {
        if !window.is_active() {
            if let Ok(mut app_state) = state.try_borrow_mut() {
                app_state.pending_focus_restore = target;
            }
            return;
        }
        if GtkWindowExt::focus(&window).is_some() {
            return;
        }
        if let Some(target) = target {
            if let Some(pane_widget) = resolve_focus_restore_target(&state, &target) {
                // Selecting another tab while Limux was inactive is a
                // deliberate focus target even before its terminal receives
                // the first click. Do not switch back to the old tab.
                if pane::active_pane_and_tab_id(&pane_widget)
                    .is_some_and(|(_, tab_id)| tab_id != target.tab_id)
                {
                    return;
                }
                if pane::focus_active_tab_in_pane(&pane_widget) {
                    return;
                }
            }
        }
        let active_root = state
            .try_borrow()
            .ok()
            .and_then(|s| s.active_workspace().map(|workspace| workspace.root.clone()));
        if let Some(root) = active_root {
            focus_workspace_entrypoint(&root);
        }
    });
}

fn restore_pending_focus_if_idle(state: &State, window: &gtk::Window) {
    let pending = state
        .try_borrow_mut()
        .map(|mut state| state.pending_focus_restore.take())
        .unwrap_or(None);
    if let Some(target) = pending {
        schedule_focus_restore_if_idle(state, window, Some(target));
    }
}

fn capture_focus_restore_target(state: &State) -> Option<FocusRestoreTarget> {
    let (workspace_id, split_container, window, last_target) = {
        let app_state = state.try_borrow().ok()?;
        let workspace = app_state.active_workspace()?;
        (
            workspace.id.clone(),
            workspace.split_container.clone(),
            app_state.window.clone(),
            app_state.last_focused_surface.clone(),
        )
    };

    let mut focused_widget = GtkWindowExt::focus(&window);
    while let Some(widget) = focused_widget {
        if pane::is_live_pane(&widget) {
            if let Some(target) =
                focus_restore_target_for_pane(&workspace_id, &split_container, &widget)
            {
                if let Ok(mut app_state) = state.try_borrow_mut() {
                    app_state.last_focused_surface = Some(target.clone());
                }
                return Some(target);
            }
        }
        focused_widget = widget.parent();
    }

    if let Some(target) = last_target.filter(|target| target.workspace_id == workspace_id) {
        if let Some(pane_widget) = resolve_focus_restore_target(state, &target) {
            return focus_restore_target_for_pane(&workspace_id, &split_container, &pane_widget);
        }
    }

    let shown_pane = split_container.shown_pane();
    let target = focus_restore_target_for_pane(&workspace_id, &split_container, &shown_pane);
    if let Some(target) = target.as_ref() {
        if let Ok(mut app_state) = state.try_borrow_mut() {
            app_state.last_focused_surface = Some(target.clone());
        }
    }
    target
}

fn focus_restore_target_for_pane(
    workspace_id: &str,
    split_container: &SplitTreeContainer,
    pane_widget: &gtk::Widget,
) -> Option<FocusRestoreTarget> {
    if !pane::is_live_pane(pane_widget) || !split_container.contains(pane_widget) {
        return None;
    }
    let (pane_id, tab_id) = pane::active_pane_and_tab_id(pane_widget)?;
    Some(FocusRestoreTarget {
        workspace_id: workspace_id.to_string(),
        pane_id,
        tab_id,
        pane_widget: pane_widget.downgrade(),
    })
}

fn resolve_focus_restore_target(state: &State, target: &FocusRestoreTarget) -> Option<gtk::Widget> {
    let pane_widget = target.pane_widget.upgrade()?;
    let (workspace_id, root, split_container) = {
        let app_state = state.try_borrow().ok()?;
        let workspace = app_state.active_workspace()?;
        (
            workspace.id.clone(),
            workspace.root.clone(),
            workspace.split_container.clone(),
        )
    };
    if workspace_id != target.workspace_id
        || !pane::is_live_pane(&pane_widget)
        || !split_container.contains(&pane_widget)
        || pane::pane_widget_for_root(&root, target.pane_id).as_ref() != Some(&pane_widget)
        || pane::tab_title(&pane_widget, &target.tab_id).is_none()
    {
        return None;
    }
    Some(pane_widget)
}

fn record_last_focused_surface_from_window(state: &State, window: &gtk::Window) {
    let (workspace_id, split_container) = {
        let Ok(app_state) = state.try_borrow() else {
            return;
        };
        let Some(workspace) = app_state.active_workspace() else {
            return;
        };
        (workspace.id.clone(), workspace.split_container.clone())
    };

    let mut focused_widget = GtkWindowExt::focus(window);
    while let Some(widget) = focused_widget {
        if pane::is_live_pane(&widget) {
            if let Some(target) =
                focus_restore_target_for_pane(&workspace_id, &split_container, &widget)
            {
                if let Ok(mut app_state) = state.try_borrow_mut() {
                    note_workspace_pane_focus(&mut app_state, &workspace_id, target.pane_id);
                    app_state.last_focused_surface = Some(target);
                }
                read_tab_once_focused(&widget);
                return;
            }
        }
        focused_widget = widget.parent();
    }
}

/// Read the active tab of the pane the focus settles in. A split rebuild moves
/// the focus through other panes first, and they must keep their marks.
fn read_tab_once_focused(pane_widget: &gtk::Widget) {
    let pane_widget = pane_widget.downgrade();
    glib::idle_add_local_once(move || {
        if let Some(pane_widget) = pane_widget
            .upgrade()
            .filter(crate::terminal::focus_is_within)
        {
            pane::read_active_tab_in_pane(&pane_widget);
        }
    });
}

fn first_leaf_pane(widget: &gtk::Widget) -> gtk::Widget {
    if pane::is_live_pane(widget) {
        return widget.clone();
    }

    if let Some(stack) = widget.downcast_ref::<gtk::Stack>() {
        if let Some(visible) = stack.visible_child() {
            return first_leaf_pane(&visible);
        }
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        if !current.get_visible() {
            child = current.next_sibling();
            continue;
        }
        let candidate = first_leaf_pane(&current);
        if pane::is_live_pane(&candidate) {
            return candidate;
        }
        child = current.next_sibling();
    }

    widget.clone()
}

/// Default sidebar width in pixels.
const SIDEBAR_WIDTH: i32 = 220;

fn sidebar_target_is_visible(state: &AppState) -> bool {
    state.sidebar_animation.as_ref().map_or_else(
        || sidebar_is_visible(state),
        |animation| animation.value_to() > 10.0,
    )
}

fn sync_sidebar_toggle(state: &State) {
    let (button, visible, shortcut) = {
        let s = state.borrow();
        let Some(button) = s.sidebar_toggle.clone() else {
            return;
        };
        (
            button,
            sidebar_target_is_visible(&s),
            s.shortcuts.display_label_for_id(ShortcutId::ToggleSidebar),
        )
    };
    let label = if visible {
        "Hide sidebar"
    } else {
        "Show sidebar"
    };
    let tooltip = shortcut.map_or_else(|| label.to_string(), |key| format!("{label} ({key})"));
    button.set_active(visible);
    button.set_tooltip_text(Some(&tooltip));
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    button.update_state(&[gtk::accessible::State::Expanded(Some(visible))]);
}

fn top_bar_should_be_visible(configured: bool, toggled: bool, fullscreen: bool) -> bool {
    configured && toggled && !fullscreen
}

fn sync_top_bar_visibility(state: &State) {
    apply_top_bar_mode(state);
}

fn toggle_top_bar(state: &State) {
    {
        let mut s = state.borrow_mut();
        s.top_bar_visible = !s.top_bar_visible;
    }
    sync_top_bar_visibility(state);
    request_session_save(state);
}

fn toggle_fullscreen(state: &State) {
    let window = state.borrow().window.clone();
    if gtk::prelude::GtkWindowExt::is_fullscreen(&window) {
        window.unfullscreen();
    } else {
        window.fullscreen();
    }
}

fn toggle_sidebar(state: &State) {
    let (sidebar_shell, sidebar_handle, current, is_visible, target_width, prior_animation, epoch) = {
        let mut s = state.borrow_mut();
        let current = sidebar_width(&s.sidebar_shell);
        let is_visible = sidebar_target_is_visible(&s);
        if is_visible && s.sidebar_animation.is_none() {
            s.sidebar_expanded_width = current;
        }
        let target_width = s.sidebar_expanded_width.max(SIDEBAR_WIDTH);
        let prior_animation = s.sidebar_animation.take();
        s.sidebar_animation_epoch = s.sidebar_animation_epoch.wrapping_add(1);
        (
            s.sidebar_shell.clone(),
            s.sidebar_handle.clone(),
            current,
            is_visible,
            target_width,
            prior_animation,
            s.sidebar_animation_epoch,
        )
    };

    if let Some(animation) = prior_animation {
        animation.pause();
    }

    if is_visible {
        // Collapse: animate position to 0, then hide sidebar.
        let target = adw::CallbackAnimationTarget::new({
            let sidebar_shell = sidebar_shell.clone();
            move |value| {
                set_sidebar_width(&sidebar_shell, value as i32);
            }
        });
        let animation = adw::TimedAnimation::builder()
            .widget(&sidebar_shell)
            .value_from(current as f64)
            .value_to(0.0)
            .duration(200)
            .easing(adw::Easing::EaseInOutCubic)
            .target(&target)
            .build();
        let state_for_done = state.clone();
        animation.connect_done(move |_| {
            let (is_current, guard) = {
                let mut s = state_for_done.borrow_mut();
                if s.sidebar_animation_epoch != epoch {
                    (false, None)
                } else {
                    s.sidebar_animation = None;
                    (true, s.sidebar_animation_guard.take())
                }
            };
            if is_current {
                set_sidebar_state_widgets(&sidebar_shell, &sidebar_handle, 0, false);
                apply_top_bar_mode(&state_for_done);
                sync_sidebar_toggle(&state_for_done);
                request_session_save(&state_for_done);
                // Drop the animation guard on the next idle tick so GTK settles the
                // final hidden handle / top-bar allocation before flushing a single
                // terminal resize per pane.
                glib::idle_add_local_once(move || {
                    drop(guard);
                });
            }
        });
        {
            let guard = crate::terminal::begin_layout_animation();
            let mut s = state.borrow_mut();
            s.sidebar_animation = Some(animation.clone());
            s.sidebar_animation_guard = Some(guard);
        }
        sync_sidebar_toggle(state);
        animation.play();
    } else {
        // Expand from the current position to the remembered width.
        {
            let guard = crate::terminal::begin_layout_animation();
            state.borrow_mut().sidebar_animation_guard = Some(guard);
        }
        set_sidebar_state_widgets(&sidebar_shell, &sidebar_handle, current, true);
        apply_top_bar_mode(state);
        let target = adw::CallbackAnimationTarget::new({
            let sidebar_shell = sidebar_shell.clone();
            move |value| {
                set_sidebar_width(&sidebar_shell, value as i32);
            }
        });
        let animation = adw::TimedAnimation::builder()
            .widget(&sidebar_shell)
            .value_from(current as f64)
            .value_to(target_width as f64)
            .duration(200)
            .easing(adw::Easing::EaseInOutCubic)
            .target(&target)
            .build();
        let state_for_done = state.clone();
        animation.connect_done(move |_| {
            let (is_current, guard) = {
                let mut s = state_for_done.borrow_mut();
                if s.sidebar_animation_epoch != epoch {
                    (false, None)
                } else {
                    s.sidebar_animation = None;
                    (true, s.sidebar_animation_guard.take())
                }
            };
            if is_current {
                sync_sidebar_toggle(&state_for_done);
                request_session_save(&state_for_done);
                glib::idle_add_local_once(move || {
                    drop(guard);
                });
            }
        });
        state.borrow_mut().sidebar_animation = Some(animation.clone());
        sync_sidebar_toggle(state);
        animation.play();
    }
}

// ---------------------------------------------------------------------------
// Split / close pane operations
// ---------------------------------------------------------------------------

struct SplitPaneOptions {
    initial_state: Option<PaneState>,
    skip_default_tab: bool,
    inherit_active_directory: bool,
    new_pane_first: bool,
    persist: bool,
    suppress_initial_autostart: bool,
}

fn split_pane(
    state: &State,
    ws_id: &str,
    pane_widget: &gtk::Widget,
    orientation: gtk::Orientation,
    options: SplitPaneOptions,
) -> Option<gtk::Widget> {
    let (shortcuts, wd, autostart_command, container) = {
        let s = state.borrow();
        let workspace = s.workspaces.iter().find(|w| w.id == ws_id);
        (
            s.shortcuts.clone(),
            workspace.and_then(|ws| ws.folder_path.clone().or_else(|| ws.cwd.borrow().clone())),
            workspace.map(|ws| ws.autostart_command.clone()),
            workspace.map(|ws| ws.split_container.clone()),
        )
    };
    let container = container?;
    let autostart_command = autostart_command?;
    if !container.contains(pane_widget) || !container.can_split(pane_widget, orientation) {
        return None;
    }

    let inherited_ssh = if options.initial_state.is_none() && !options.skip_default_tab {
        pane::active_terminal_ssh_for_widget(pane_widget).map(|ssh| PaneState::ssh(ssh.new_tab()))
    } else {
        None
    };
    let new_pane = create_pane_for_workspace(
        state,
        &shortcuts,
        ws_id,
        wd.as_deref(),
        autostart_command,
        PaneCreationOptions {
            initial_state: options.initial_state.as_ref().or(inherited_ssh.as_ref()),
            skip_default_tab: options.skip_default_tab || options.inherit_active_directory,
            suppress_initial_autostart: options.suppress_initial_autostart,
            initial_command: None,
        },
    );
    if options.inherit_active_directory && inherited_ssh.is_none() {
        let directory = pane::active_tab_working_directory(pane_widget).or(wd);
        pane::add_terminal_tab_to_pane_in_directory(
            &new_pane.clone().upcast(),
            directory.as_deref(),
        );
    }

    // Mutate the data model and trigger async widget tree rebuild.
    // The existing pane's GLArea will be unrealized then re-realized
    // on separate ticks, avoiding the GTK4 GLArea breakage.
    if !container.split(
        pane_widget,
        new_pane.clone().upcast(),
        orientation,
        options.new_pane_first,
        layout_state::DEFAULT_SPLIT_RATIO,
    ) {
        pane::retire_pane(new_pane.upcast_ref());
        return None;
    }

    let new_pane_widget: gtk::Widget = new_pane.upcast();
    if let (Some(source_summary), Some(new_summary)) = (
        pane::active_surface_summary(pane_widget),
        pane::active_surface_summary(&new_pane_widget),
    ) {
        note_workspace_pane_focus_with_seed(
            &mut state.borrow_mut(),
            ws_id,
            new_summary.pane_id,
            Some(source_summary.pane_id),
        );
    }

    if options.persist {
        request_session_save(state);
    }
    Some(new_pane_widget)
}

fn open_url_in_browser_tab(state: &State, ws_id: &str, pane_widget: &gtk::Widget, url: &str) {
    let right_pane = pane_in_direction(state, pane_widget, Direction::Right);
    crate::browser_link::open_in_right_pane(
        pane_widget,
        right_pane.as_ref(),
        || {
            split_pane(
                state,
                ws_id,
                pane_widget,
                gtk::Orientation::Horizontal,
                SplitPaneOptions {
                    initial_state: Some(PaneState::browser_only(Some(url))),
                    skip_default_tab: false,
                    inherit_active_directory: false,
                    new_pane_first: false,
                    persist: true,
                    suppress_initial_autostart: false,
                },
            )
            .is_some()
        },
        |target| pane::add_browser_tab_to_pane_with_uri(target, Some(url)),
    );
}

fn remove_pane(state: &State, ws_id: &str, pane_widget: &gtk::Widget) {
    remove_pane_internal(state, ws_id, pane_widget, true);
}

fn should_keep_workspace_open_for_empty_pane(
    state: &State,
    ws_id: &str,
    reason: pane::PaneEmptyReason,
) -> bool {
    let enabled = state
        .borrow()
        .config
        .borrow()
        .workspace
        .keep_open_after_last_terminal_closes;

    keep_workspace_open_after_empty_pane(enabled, reason, has_only_one_pane(state, ws_id))
}

fn has_only_one_pane(state: &State, ws_id: &str) -> bool {
    state
        .borrow()
        .workspaces
        .iter()
        .find(|workspace| workspace.id == ws_id)
        .is_some_and(|workspace| workspace.split_container.is_single_pane())
}

fn keep_workspace_open_after_empty_pane(
    enabled: bool,
    reason: pane::PaneEmptyReason,
    is_only_pane: bool,
) -> bool {
    enabled && reason == pane::PaneEmptyReason::ClosedLastTerminal && is_only_pane
}

fn remove_pane_internal(state: &State, ws_id: &str, pane_widget: &gtk::Widget, persist: bool) {
    let container = {
        let s = state.borrow();
        s.workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .map(|ws| ws.split_container.clone())
    };

    let Some(container) = container else { return };

    // If this is the only pane, close the entire workspace. Its last tab or
    // pane is already gone, so the delete hook cannot keep it open.
    if container.is_single_pane() {
        let context = gui_hooks::workspace_hook_context(state, ws_id);
        gui_hooks::notify_gui_hook(state, GuiHookEvent::OnWorkspaceDelete, &context);
        close_workspace_by_id(state, ws_id);
        gui_hooks::notify_gui_hook(state, GuiHookEvent::AfterWorkspaceDelete, &context);
        return;
    }

    // Mutate the data model and trigger async widget tree rebuild
    if !container.remove(pane_widget) {
        return;
    }
    pane::retire_pane(pane_widget);
    sync_workspace_unread(state, ws_id);

    if persist {
        request_session_save(state);
    }
}

fn handle_split_with_tab(
    state: &State,
    ws_id: &str,
    source_pane: &gtk::Widget,
    target_pane: &gtk::Widget,
    orientation: gtk::Orientation,
    tab_id: &str,
    new_pane_first: bool,
) {
    if pane::tab_title(source_pane, tab_id).is_none() {
        return;
    }
    let new_pane = split_pane(
        state,
        ws_id,
        target_pane,
        orientation,
        SplitPaneOptions {
            initial_state: None,
            skip_default_tab: true,
            inherit_active_directory: false,
            new_pane_first,
            persist: false,
            suppress_initial_autostart: false,
        },
    );
    let Some(new_pane) = new_pane else { return };
    if pane::move_tab_to_pane(source_pane, tab_id, &new_pane) {
        request_session_save(state);
    }
}

/// Find the focused pane widget (a gtk::Box with class limux-pane-toolbar child)
/// by walking up from the currently focused widget.
fn find_leaf_focused_pane(state: &State) -> Option<(String, gtk::Widget)> {
    let (ws_id, ws_root, stack) = {
        let s = state.borrow();
        let ws = s.active_workspace()?;
        (ws.id.clone(), ws.root.clone(), s.stack.clone())
    };

    // Get the window's focus widget and walk up to find a pane Box
    let window = stack.root()?.downcast::<gtk::Window>().ok()?;
    let focus = gtk::prelude::GtkWindowExt::focus(&window)?;

    // A retiring pane can retain focus until its teardown frame. Only accept
    // live panes inside the active workspace.
    let mut widget: Option<gtk::Widget> = Some(focus);
    while let Some(w) = widget {
        if pane::is_live_pane(&w) && split_tree::is_visible_within_root(&w, &ws_root) {
            return Some((ws_id, w));
        }
        widget = w.parent();
    }
    None
}

fn find_focused_pane(state: &State) -> Option<(String, gtk::Widget)> {
    if let Some(found) = find_leaf_focused_pane(state) {
        return Some(found);
    }

    // The widget tree may still hold closed panes or be mid-rebuild; the
    // model does not.
    let s = state.borrow();
    let ws = s.active_workspace()?;
    Some((ws.id.clone(), ws.split_container.shown_pane()))
}

fn focused_shortcut_target(state: &State) -> pane::FocusedShortcutTarget {
    let Some((_ws_id, pane_widget)) = find_leaf_focused_pane(state) else {
        return pane::FocusedShortcutTarget::None;
    };
    pane::focused_shortcut_target(&pane_widget)
}

fn show_runtime_error(state: &State, title: &str, detail: &str) {
    let window = state.borrow().window.clone();
    let dialog = gtk::AlertDialog::builder()
        .modal(true)
        .message(title)
        .detail(detail)
        .build();
    dialog.show(Some(&window));
}

fn quit_app(state: &State) {
    let window = state.borrow().window.clone();
    window.close();
}

fn new_instance_command(exe: &Path) -> std::process::Command {
    // An AppImage launcher prepares the WebKit runtime of one instance and
    // removes it when that instance ends, so every instance needs its own.
    let launcher = exe.with_file_name("appimage-host-launcher.sh");
    let program = if launcher.is_file() { &launcher } else { exe };
    let mut command = std::process::Command::new(program);
    for (name, value) in crate::launch_environment() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    // New windows must negotiate their own control socket rather than
    // inheriting the parent instance's socket or terminal identity.
    for var in [
        "LIMUX_SOCKET",
        "LIMUX_SOCKET_PATH",
        "LIMUX_WORKSPACE_ID",
        "LIMUX_PANE_ID",
        "LIMUX_SURFACE_ID",
        "LIMUX_TAB_ID",
    ] {
        command.env_remove(var);
    }
    command
}

fn spawn_new_instance(state: &State) -> bool {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            let detail = format!("Failed to resolve the current Limux executable: {err}");
            eprintln!("limux: {detail}");
            show_runtime_error(state, "Failed to open a new Limux instance", &detail);
            return false;
        }
    };

    match new_instance_command(&exe).spawn() {
        Ok(child) => {
            glib::child_watch_add_local(glib::Pid(child.id() as i32), |_, _| {});
            true
        }
        Err(err) => {
            let detail = format!("Failed to launch a new Limux instance: {err}");
            eprintln!("limux: {detail}");
            show_runtime_error(state, "Failed to open a new Limux instance", &detail);
            false
        }
    }
}

fn dispatch_terminal_command(state: &State, command: ShortcutCommand) -> bool {
    let pane::FocusedShortcutTarget::Terminal(target) = focused_shortcut_target(state) else {
        return false;
    };

    match command {
        ShortcutCommand::SurfaceFind => target.show_find(),
        ShortcutCommand::SurfaceFindNext => target.find_next(),
        ShortcutCommand::SurfaceFindPrevious => target.find_previous(),
        ShortcutCommand::SurfaceFindHide => target.hide_find(),
        ShortcutCommand::SurfaceUseSelectionForFind => target.use_selection_for_find(),
        ShortcutCommand::TerminalClearScrollback => target.perform_binding_action("clear_screen"),
        ShortcutCommand::TerminalCopy => target.copy_selection_to_clipboard(),
        ShortcutCommand::TerminalPaste => target.perform_binding_action("paste_from_clipboard"),
        ShortcutCommand::TerminalIncreaseFontSize => persist_font_size_delta(state, 1.0),
        ShortcutCommand::TerminalDecreaseFontSize => persist_font_size_delta(state, -1.0),
        ShortcutCommand::TerminalResetFontSize => persist_font_size_reset(state),
        _ => false,
    }
}

fn persist_font_size_delta(state: &State, delta: f32) -> bool {
    let (current, base_size) = {
        let s = state.borrow();
        let cfg = s.config.borrow();
        (
            cfg.font_size,
            cfg.terminal_font
                .size
                .unwrap_or_else(crate::terminal::default_font_size),
        )
    };
    let new_size = font_size_after_delta(current, base_size, delta);

    if let Err(err) = persist_font_size(state, Some(new_size)) {
        show_font_size_save_error(state, err);
        return false;
    }

    settings_editor::refresh_terminal_font_rows(&state.borrow().config.borrow());
    broadcast_font_size(new_size);
    true
}

fn persist_font_size_reset(state: &State) -> bool {
    if let Err(err) = persist_font_size(state, None) {
        show_font_size_save_error(state, err);
        return false;
    }

    settings_editor::refresh_terminal_font_rows(&state.borrow().config.borrow());
    crate::terminal::broadcast_binding_action("reset_font_size");
    true
}

fn persist_font_size(state: &State, font_size: Option<f32>) -> Result<(), String> {
    let previous = {
        let s = state.borrow();
        let previous = s.config.borrow().clone();
        previous
    };
    let mut updated = previous.clone();
    updated.font_size = font_size;
    app_config::save(&previous, &updated)?;

    state.borrow().config.borrow_mut().font_size = font_size;
    Ok(())
}

fn font_size_after_delta(current: Option<f32>, default: f32, delta: f32) -> f32 {
    (current.unwrap_or(default) + delta).clamp(1.0, 255.0)
}

fn show_font_size_save_error(state: &State, err: String) {
    let detail = format!("Failed to save Limux settings: {err}");
    eprintln!("limux: {detail}");
    show_runtime_error(state, "Failed to save settings", &detail);
}

fn broadcast_font_size(size: f32) {
    let action = format!("set_font_size:{size}");
    crate::terminal::broadcast_binding_action(&action);
}

fn browser_command_requires_existing_target(command: ShortcutCommand) -> bool {
    command != ShortcutCommand::OpenBrowserInSplit
}

fn dispatch_browser_command(state: &State, command: ShortcutCommand) -> bool {
    if !browser_command_requires_existing_target(command) {
        let uri = match focused_shortcut_target(state) {
            pane::FocusedShortcutTarget::Browser(target) => target.current_uri(),
            _ => None,
        };
        let Some((ws_id, pane_widget)) = find_leaf_focused_pane(state) else {
            return false;
        };
        return split_pane(
            state,
            &ws_id,
            &pane_widget,
            gtk::Orientation::Horizontal,
            SplitPaneOptions {
                initial_state: Some(PaneState::browser_only(uri.as_deref())),
                skip_default_tab: false,
                inherit_active_directory: false,
                new_pane_first: false,
                persist: true,
                suppress_initial_autostart: false,
            },
        )
        .is_some();
    }

    let pane::FocusedShortcutTarget::Browser(target) = focused_shortcut_target(state) else {
        return false;
    };

    match command {
        ShortcutCommand::BrowserFocusLocation => target.focus_location(),
        ShortcutCommand::BrowserBack => target.go_back(),
        ShortcutCommand::BrowserForward => target.go_forward(),
        ShortcutCommand::BrowserReload => target.reload(),
        ShortcutCommand::BrowserInspector => target.show_inspector(),
        ShortcutCommand::BrowserConsole => target.show_console(),
        ShortcutCommand::SurfaceFind => target.show_find(),
        ShortcutCommand::SurfaceFindNext => target.find_next(),
        ShortcutCommand::SurfaceFindPrevious => target.find_previous(),
        ShortcutCommand::SurfaceFindHide => target.hide_find(),
        ShortcutCommand::SurfaceUseSelectionForFind => target.use_selection_for_find(),
        _ => false,
    }
}

fn split_focused_pane(state: &State, orientation: gtk::Orientation) {
    if let Some((ws_id, pane_widget)) = find_focused_pane(state) {
        let _ = split_pane(
            state,
            &ws_id,
            &pane_widget,
            orientation,
            SplitPaneOptions {
                initial_state: None,
                skip_default_tab: false,
                inherit_active_directory: true,
                new_pane_first: false,
                persist: true,
                suppress_initial_autostart: false,
            },
        );
    }
}

fn cycle_focused_pane_tab(state: &State, delta: i32) {
    if let Some((_ws_id, pane_widget)) = find_focused_pane(state) {
        pane::cycle_tab_in_pane(&pane_widget, delta);
    }
}

fn close_focused_pane(state: &State) {
    if let Some((ws_id, pane_widget)) = find_focused_pane(state) {
        // Closing the only pane would close the workspace with all its tabs.
        if !has_only_one_pane(state, &ws_id) {
            remove_pane(state, &ws_id, &pane_widget);
        }
    }
}

fn close_focused_tab(state: &State) {
    let Some((_ws_id, pane_widget)) = find_focused_pane(state) else {
        return;
    };

    if let Some(tab_id) = pane::active_tab_in_pane(&pane_widget) {
        pane::close_tab_in_pane(&pane_widget, &tab_id);
    }
}

fn toggle_focused_pane_zoom(state: &State) {
    let Some((ws_id, pane_widget)) = find_focused_pane(state) else {
        return;
    };
    let container = {
        let s = state.borrow();
        s.workspaces
            .iter()
            .find(|workspace| workspace.id == ws_id)
            .map(|workspace| workspace.split_container.clone())
    };
    if let Some(container) = container {
        container.toggle_zoom(&pane_widget);
    }
}

fn add_tab_to_focused_pane(_state: &State, _browser: bool) {
    if let Some((_ws_id, pane_widget)) = find_focused_pane(_state) {
        if _browser {
            pane::add_browser_tab_to_pane(&pane_widget);
        } else {
            pane::add_terminal_tab_to_pane(&pane_widget);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::glib;
    use super::gtk;
    use super::gtk::ffi;
    use super::gtk::gdk;
    use super::ToVariant;
    use gtk::prelude::*;

    #[test]
    fn top_bar_visibility_respects_both_preferences_and_fullscreen() {
        for (configured, toggled, fullscreen, expected) in [
            (false, false, false, false),
            (false, false, true, false),
            (false, true, false, false),
            (false, true, true, false),
            (true, false, false, false),
            (true, false, true, false),
            (true, true, false, true),
            (true, true, true, false),
        ] {
            assert_eq!(
                super::top_bar_should_be_visible(configured, toggled, fullscreen),
                expected
            );
        }
    }
    use super::{
        browser_command_requires_existing_target, build_window_css, commit_inline_rename_for_click,
        desktop_notification_action_from_signal, desktop_notification_actions,
        desktop_notification_activation_token_from_signal,
        desktop_notification_closed_id_from_signal, desktop_notification_id_from_response,
        directional_neighbor_score, find_leaf_pane, font_size_after_delta, ghostty_prefers_dark,
        gtk_system_prefers_dark_from_raw, has_unread, initial_workspace_state,
        keep_workspace_open_after_empty_pane, next_active_workspace_index,
        normalize_autostart_command, pane_create_split_placement, queue_session_save_request,
        resolve_pane_create_source_id, resolved_system_prefers_dark, sanitize_background_opacity,
        shortcut_allowed_while_find_active, shortcut_blocked_by_editable,
        shortcut_command_from_key_event, shortcut_dispatch_propagation,
        should_emit_desktop_notification, tab_drag_workspace_seed, use_opaque_window_background,
        validate_workspace_folder_input_with_dirs, workspace_autostart_dialog_dismisses,
        workspace_drop_layout_path, workspace_folder_path_from_input,
        workspace_notification_message, workspace_path_visible, Direction, EditableCaptureContext,
        NeighborScore, PaneBounds, PaneCreateDirection, PaneCreateTargetError,
        PortalColorSchemePreference, SessionSaveAccess, SessionSaveRequest, WorkspaceSeedSource,
        BASE_CSS, HOST_ENTRY_CSS_CLASS, WORKSPACE_RENAME_ENTRY_CSS_CLASS,
        WORKSPACE_RENAME_ENTRY_CSS_CLASSES,
    };
    use crate::layout_state::{LayoutNodeState, PaneState, SplitOrientation, SplitState};
    use crate::shortcut_config::{
        default_shortcuts, resolve_shortcuts_from_str, EditableCapturePolicy, ShortcutCommand,
    };
    #[derive(Default)]
    struct TestSessionSaveState {
        persistence_suspended: bool,
        save_queued: bool,
    }

    impl SessionSaveAccess for TestSessionSaveState {
        fn persistence_suspended(&self) -> bool {
            self.persistence_suspended
        }

        fn save_queued(&self) -> bool {
            self.save_queued
        }

        fn set_save_queued(&mut self, queued: bool) {
            self.save_queued = queued;
        }
    }

    #[test]
    fn workspace_autostart_normalizes_command_and_empty_input() {
        assert_eq!(
            normalize_autostart_command("  ssh user@server  ").as_deref(),
            Some("ssh user@server")
        );
        assert_eq!(normalize_autostart_command("  \t "), None);
    }

    #[test]
    fn new_instance_starts_through_the_appimage_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("limux-host");
        let program =
            || std::path::PathBuf::from(super::new_instance_command(&exe).get_program().to_owned());
        assert_eq!(program(), exe);
        let launcher = dir.path().join("appimage-host-launcher.sh");
        std::fs::write(&launcher, "").unwrap();
        assert_eq!(program(), launcher);

        let command = super::new_instance_command(&exe);
        let envs: std::collections::HashMap<_, _> = command
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.is_some()))
            .collect();
        for var in [
            "LIMUX_SOCKET",
            "LIMUX_SOCKET_PATH",
            "LIMUX_WORKSPACE_ID",
            "LIMUX_PANE_ID",
            "LIMUX_SURFACE_ID",
            "LIMUX_TAB_ID",
        ] {
            assert_eq!(
                envs.get(var),
                Some(&false),
                "new_instance_command must remove inherited {var}"
            );
        }
    }

    #[test]
    fn workspace_autostart_dialog_dismisses_only_escape() {
        assert!(workspace_autostart_dialog_dismisses(gdk::Key::Escape));
        assert!(!workspace_autostart_dialog_dismisses(gdk::Key::Return));
    }

    #[test]
    fn workspace_lifecycle_preference_only_preserves_a_single_closed_pane() {
        assert!(keep_workspace_open_after_empty_pane(
            true,
            crate::pane::PaneEmptyReason::ClosedLastTerminal,
            true,
        ));
        assert!(!keep_workspace_open_after_empty_pane(
            false,
            crate::pane::PaneEmptyReason::ClosedLastTerminal,
            true,
        ));
        assert!(!keep_workspace_open_after_empty_pane(
            true,
            crate::pane::PaneEmptyReason::ClosedLastTerminal,
            false,
        ));
        assert!(!keep_workspace_open_after_empty_pane(
            true,
            crate::pane::PaneEmptyReason::ClosedLastTab,
            true,
        ));
        assert!(!keep_workspace_open_after_empty_pane(
            true,
            crate::pane::PaneEmptyReason::MovedLastTabOut,
            true,
        ));
    }

    #[test]
    fn sanitize_background_opacity_clamps_invalid_values() {
        assert_eq!(sanitize_background_opacity(f64::NAN), 1.0);
        assert_eq!(sanitize_background_opacity(-0.2), 0.0);
        assert_eq!(sanitize_background_opacity(1.7), 1.0);
        assert_eq!(sanitize_background_opacity(0.42), 0.42);
    }

    #[test]
    fn transparent_window_background_only_applies_below_full_opacity() {
        assert!(!use_opaque_window_background(0.8));
        assert!(use_opaque_window_background(1.0));
        assert!(use_opaque_window_background(5.0));
        assert!(use_opaque_window_background(f64::NAN));
    }

    #[test]
    fn directional_neighbor_score_prefers_row_overlap_when_moving_left() {
        let current = PaneBounds {
            left: 100.0,
            top: 100.0,
            right: 200.0,
            bottom: 200.0,
        };
        let top_left = PaneBounds {
            left: 0.0,
            top: 0.0,
            right: 100.0,
            bottom: 100.0,
        };
        let bottom_left = PaneBounds {
            left: 0.0,
            top: 100.0,
            right: 100.0,
            bottom: 200.0,
        };

        let top_score =
            directional_neighbor_score(current, top_left, Direction::Left).expect("top score");
        let bottom_score = directional_neighbor_score(current, bottom_left, Direction::Left)
            .expect("bottom score");

        assert_eq!(
            top_score,
            NeighborScore {
                has_overlap: false,
                overlap: 0,
                gap: 0,
                center_delta: 100,
            }
        );
        assert_eq!(
            bottom_score,
            NeighborScore {
                has_overlap: true,
                overlap: 100,
                gap: 0,
                center_delta: 0,
            }
        );
    }

    #[test]
    fn directional_neighbor_score_prefers_column_overlap_when_moving_up() {
        let current = PaneBounds {
            left: 100.0,
            top: 100.0,
            right: 200.0,
            bottom: 200.0,
        };
        let top_left = PaneBounds {
            left: 0.0,
            top: 0.0,
            right: 100.0,
            bottom: 100.0,
        };
        let top_right = PaneBounds {
            left: 100.0,
            top: 0.0,
            right: 200.0,
            bottom: 100.0,
        };

        let left_score =
            directional_neighbor_score(current, top_left, Direction::Up).expect("left score");
        let right_score =
            directional_neighbor_score(current, top_right, Direction::Up).expect("right score");

        assert_eq!(left_score.overlap, 0);
        assert_eq!(right_score.overlap, 100);
        assert!(right_score.has_overlap);
    }

    #[test]
    fn pane_create_split_placement_maps_direction_to_orientation_and_order() {
        assert_eq!(
            pane_create_split_placement(PaneCreateDirection::Left),
            super::PaneCreateSplitPlacement {
                orientation: super::gtk::Orientation::Horizontal,
                new_pane_first: true,
            }
        );
        assert_eq!(
            pane_create_split_placement(PaneCreateDirection::Right),
            super::PaneCreateSplitPlacement {
                orientation: super::gtk::Orientation::Horizontal,
                new_pane_first: false,
            }
        );
        assert_eq!(
            pane_create_split_placement(PaneCreateDirection::Up),
            super::PaneCreateSplitPlacement {
                orientation: super::gtk::Orientation::Vertical,
                new_pane_first: true,
            }
        );
        assert_eq!(
            pane_create_split_placement(PaneCreateDirection::Down),
            super::PaneCreateSplitPlacement {
                orientation: super::gtk::Orientation::Vertical,
                new_pane_first: false,
            }
        );
    }

    #[test]
    fn pane_create_source_prefers_surface_then_pane_then_active_focus_then_first_leaf() {
        let panes = [10, 20, 30];

        assert_eq!(
            resolve_pane_create_source_id(Some(20), Some(10), Some(30), true, &panes),
            Ok(20)
        );
        assert_eq!(
            resolve_pane_create_source_id(None, Some(10), Some(30), true, &panes),
            Ok(10)
        );
        assert_eq!(
            resolve_pane_create_source_id(None, None, Some(30), true, &panes),
            Ok(30)
        );
        assert_eq!(
            resolve_pane_create_source_id(None, None, Some(30), false, &panes),
            Ok(10)
        );
    }

    #[test]
    fn pane_create_source_reports_invalid_pane_and_empty_workspace() {
        assert_eq!(
            resolve_pane_create_source_id(None, Some(99), Some(20), true, &[10, 20]),
            Err(PaneCreateTargetError::InvalidPaneId(99))
        );
        assert_eq!(
            resolve_pane_create_source_id(None, None, None, true, &[]),
            Err(PaneCreateTargetError::NoPanes)
        );
    }

    #[test]
    fn build_window_css_uses_resolved_background_opacity() {
        let css = build_window_css(0.42);
        assert!(css.contains(".limux-host-entry"));
        assert!(css.contains(".limux-host-entry text"));
        assert!(css.contains(".limux-host-entry text placeholder"));
        assert!(css.contains(".limux-content"));
        assert!(css.contains("background-color: rgba(23, 23, 23, 0.420);"));
    }

    #[test]
    fn font_size_after_delta_uses_default_when_unset() {
        assert_eq!(font_size_after_delta(None, 12.0, 1.0), 13.0);
    }

    #[test]
    fn font_size_after_delta_clamps_to_supported_range() {
        assert_eq!(font_size_after_delta(Some(1.0), 12.0, -5.0), 1.0);
        assert_eq!(font_size_after_delta(Some(255.0), 12.0, 5.0), 255.0);
    }

    #[test]
    fn base_css_defines_theme_aware_host_entry_styles() {
        assert!(BASE_CSS.contains(":root"));
        assert!(BASE_CSS.contains("@media (prefers-color-scheme: dark)"));
        assert!(BASE_CSS.contains(".limux-host-entry"));
        assert!(BASE_CSS.contains(".limux-host-entry text"));
        assert!(BASE_CSS.contains(".limux-host-entry text placeholder"));
        assert!(BASE_CSS.contains("caret-color: currentColor;"));
    }

    #[test]
    fn workspace_rename_entry_uses_shared_host_entry_class() {
        assert_eq!(
            WORKSPACE_RENAME_ENTRY_CSS_CLASSES,
            [HOST_ENTRY_CSS_CLASS, WORKSPACE_RENAME_ENTRY_CSS_CLASS]
        );
        assert!(BASE_CSS.contains(".limux-ws-rename-entry"));
    }

    #[test]
    fn outside_rename_click_commits_while_inside_click_preserves_editor() {
        for (click, should_commit) in [
            (Some((0.0, 0.0)), false),
            (Some((120.0, 32.0)), false),
            (Some((-0.1, 16.0)), true),
            (Some((60.0, 32.1)), true),
            (None, true),
        ] {
            let entry_present = Cell::new(true);
            commit_inline_rename_for_click(click, 120, 32, || entry_present.set(false));
            assert_eq!(entry_present.get(), !should_commit, "click: {click:?}");
        }
    }

    #[test]
    fn desktop_notification_actions_include_default_open_action() {
        assert_eq!(
            desktop_notification_actions(),
            vec!["default".to_string(), "Open".to_string()]
        );
    }

    #[test]
    fn desktop_notification_response_and_signal_parsers_match_dbus_shapes() {
        assert_eq!(
            desktop_notification_id_from_response(&(42u32,).to_variant()),
            Some(42)
        );
        assert_eq!(
            desktop_notification_action_from_signal(&(42u32, "default".to_string()).to_variant()),
            Some((42, "default".to_string()))
        );
        assert_eq!(
            desktop_notification_activation_token_from_signal(
                &(42u32, "token-123".to_string()).to_variant()
            ),
            Some((42, "token-123".to_string()))
        );
        assert_eq!(
            desktop_notification_closed_id_from_signal(&(42u32, 2u32).to_variant()),
            Some(42)
        );
    }

    #[test]
    fn queue_session_save_request_sets_queued_once() {
        let state = Rc::new(RefCell::new(TestSessionSaveState::default()));

        assert_eq!(
            queue_session_save_request(&state),
            SessionSaveRequest::Schedule
        );
        assert!(state.borrow().save_queued);
        assert_eq!(
            queue_session_save_request(&state),
            SessionSaveRequest::Ignore
        );
    }

    #[test]
    fn queue_session_save_request_retries_when_state_is_already_borrowed() {
        let state = Rc::new(RefCell::new(TestSessionSaveState::default()));
        let borrow = state.borrow_mut();

        assert_eq!(
            queue_session_save_request(&state),
            SessionSaveRequest::RetryOnIdle
        );

        drop(borrow);
        assert!(!state.borrow().save_queued);
    }

    #[test]
    fn queue_session_save_request_ignores_suspended_persistence() {
        let state = Rc::new(RefCell::new(TestSessionSaveState {
            persistence_suspended: true,
            save_queued: false,
        }));

        assert_eq!(
            queue_session_save_request(&state),
            SessionSaveRequest::Ignore
        );
        assert!(!state.borrow().save_queued);
    }

    #[test]
    fn system_prefers_dark_from_raw_maps_known_values() {
        assert_eq!(
            gtk_system_prefers_dark_from_raw(Some(ffi::GTK_INTERFACE_COLOR_SCHEME_DARK)),
            Some(true)
        );
        assert_eq!(
            gtk_system_prefers_dark_from_raw(Some(ffi::GTK_INTERFACE_COLOR_SCHEME_LIGHT)),
            Some(false)
        );
        assert_eq!(
            gtk_system_prefers_dark_from_raw(Some(ffi::GTK_INTERFACE_COLOR_SCHEME_DEFAULT)),
            Some(false)
        );
        assert_eq!(
            gtk_system_prefers_dark_from_raw(Some(ffi::GTK_INTERFACE_COLOR_SCHEME_UNSUPPORTED)),
            None
        );
    }

    #[test]
    fn portal_color_scheme_preference_resolves_with_gnome_fallback() {
        assert_eq!(
            PortalColorSchemePreference::from_raw(1),
            Some(PortalColorSchemePreference::Dark)
        );
        assert_eq!(
            PortalColorSchemePreference::from_raw(2),
            Some(PortalColorSchemePreference::Light)
        );
        assert_eq!(
            PortalColorSchemePreference::from_raw(0),
            Some(PortalColorSchemePreference::Default)
        );
        assert_eq!(
            resolved_system_prefers_dark(PortalColorSchemePreference::Dark, Some(false)),
            Some(true)
        );
        assert_eq!(
            resolved_system_prefers_dark(PortalColorSchemePreference::Light, Some(true)),
            Some(false)
        );
        assert_eq!(
            resolved_system_prefers_dark(PortalColorSchemePreference::Default, Some(true)),
            Some(true)
        );
        assert_eq!(
            resolved_system_prefers_dark(PortalColorSchemePreference::Unknown, Some(false)),
            Some(false)
        );
    }

    #[test]
    fn ghostty_prefers_dark_uses_system_preference_when_requested() {
        assert!(ghostty_prefers_dark(
            crate::app_config::ColorScheme::System,
            Some(true),
            false
        ));
        assert!(!ghostty_prefers_dark(
            crate::app_config::ColorScheme::System,
            Some(false),
            true
        ));
        assert!(ghostty_prefers_dark(
            crate::app_config::ColorScheme::System,
            None,
            true
        ));
    }

    #[test]
    fn ghostty_prefers_dark_honors_explicit_overrides() {
        assert!(ghostty_prefers_dark(
            crate::app_config::ColorScheme::Dark,
            Some(false),
            false
        ));
        assert!(!ghostty_prefers_dark(
            crate::app_config::ColorScheme::Light,
            Some(true),
            true
        ));
    }

    #[test]
    fn workspace_notification_message_prefers_title_and_body() {
        assert_eq!(
            workspace_notification_message("Codex", "Turn complete"),
            "Codex: Turn complete"
        );
        assert_eq!(workspace_notification_message("Codex", ""), "Codex");
        assert_eq!(
            workspace_notification_message("", "Turn complete"),
            "Turn complete"
        );
        assert_eq!(
            workspace_notification_message("  ", "  "),
            "Process needs attention"
        );
    }

    #[test]
    fn desktop_notifications_only_fire_for_background_workspaces() {
        assert!(should_emit_desktop_notification(true, false, false, false));
        assert!(should_emit_desktop_notification(true, true, false, false));
        assert!(should_emit_desktop_notification(true, true, true, false));
        assert!(!should_emit_desktop_notification(
            false, false, false, false
        ));
        assert!(!should_emit_desktop_notification(true, true, true, true));
    }

    #[test]
    fn unread_terminal_cycle_walks_sidebar_order_and_wraps() {
        let stops = [(0, 1, 0), (2, 0, 1), (2, 1, 0), (4, 0, 0)];
        // Forward: the first stop after the focused terminal.
        assert_eq!(super::next_unread_stop(&stops, (0, 0, 0), true), Some(0));
        assert_eq!(super::next_unread_stop(&stops, (2, 0, 0), true), Some(1));
        assert_eq!(super::next_unread_stop(&stops, (2, 0, 1), true), Some(2));
        assert_eq!(super::next_unread_stop(&stops, (4, 0, 0), true), Some(0));
        // Backward: the last stop before it.
        assert_eq!(super::next_unread_stop(&stops, (2, 1, 0), false), Some(1));
        assert_eq!(super::next_unread_stop(&stops, (0, 1, 0), false), Some(3));
        assert_eq!(super::next_unread_stop(&stops, (3, 0, 0), false), Some(2));
        // A lone stop is always the destination; nothing unread is a no-op.
        assert_eq!(
            super::next_unread_stop(&[(1, 0, 0)], (1, 0, 0), true),
            Some(0)
        );
        assert_eq!(
            super::next_unread_stop(&[(1, 0, 0)], (1, 0, 0), false),
            Some(0)
        );
        assert_eq!(super::next_unread_stop(&[], (0, 0, 0), true), None);
    }

    #[test]
    fn workspace_badge_stays_unread_while_any_tab_is_unread() {
        assert!(has_unread(false, true));
        assert!(has_unread(true, false));
        assert!(!has_unread(false, false));
    }

    #[test]
    fn shortcut_command_from_key_event_uses_default_registry_bindings() {
        let shortcuts = default_shortcuts();

        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::T,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::T,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::NewTerminal)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::Page_Down,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::Page_Down,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::NextWorkspace)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::o,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::RecentWorkspace)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::u,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::NextUnreadTerminal)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::U,
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::PrevUnreadTerminal)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::F,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::F,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::SurfaceFind)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::C,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::C,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::TerminalCopy)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::W,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::W,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::CloseFocusedTab)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::W,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::CloseFocusedPane)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::Q,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::Q,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::QuitApp)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::N,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::NewInstance)
        );
        assert_eq!(
            shortcut_command_from_key_event(&shortcuts, gdk::Key::F11, gdk::ModifierType::empty()),
            Some(ShortcutCommand::ToggleFullscreen)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::ToggleSidebar)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::ToggleTopBar)
        );
    }

    #[test]
    fn shortcut_command_from_key_event_honors_remaps_and_disables_old_binding() {
        let shortcuts = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "toggle_sidebar": "<Ctrl><Alt>b"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::B,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::ToggleSidebar)
        );
    }

    #[test]
    fn shortcut_command_from_key_event_respects_explicit_unbinds() {
        let shortcuts = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "toggle_sidebar": null
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
    }

    #[test]
    fn shortcut_command_from_key_event_honors_super_remaps() {
        let shortcuts = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "toggle_sidebar": "<Super>b"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(&shortcuts, gdk::Key::B, gdk::ModifierType::SUPER_MASK),
            Some(ShortcutCommand::ToggleSidebar)
        );
    }

    #[test]
    fn shortcut_dispatch_propagation_stops_only_when_window_claims_shortcut() {
        assert_eq!(shortcut_dispatch_propagation(true), glib::Propagation::Stop);
        assert_eq!(
            shortcut_dispatch_propagation(false),
            glib::Propagation::Proceed
        );
    }

    #[test]
    fn shortcut_blocked_by_editable_only_bypasses_non_global_shortcuts() {
        assert!(shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::BypassInEditable,
            EditableCaptureContext {
                gtk_editable: true,
                ..EditableCaptureContext::default()
            }
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::AlwaysCapture,
            EditableCaptureContext {
                gtk_editable: true,
                ..EditableCaptureContext::default()
            }
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::BypassInEditable,
            EditableCaptureContext::default()
        ));
    }

    #[test]
    fn shortcut_blocked_by_editable_blocks_dom_editable_browser_content() {
        assert!(shortcut_blocked_by_editable(
            ShortcutCommand::BrowserReload,
            EditableCapturePolicy::BypassInEditable,
            EditableCaptureContext {
                browser_dom_editable: true,
                ..EditableCaptureContext::default()
            }
        ));
    }

    #[test]
    fn browser_find_navigation_shortcuts_are_allowed_while_find_ui_is_active() {
        let context = EditableCaptureContext {
            gtk_editable: true,
            find_active: true,
            ..EditableCaptureContext::default()
        };

        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFindNext,
            EditableCapturePolicy::BypassInEditable,
            context
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFindPrevious,
            EditableCapturePolicy::BypassInEditable,
            context
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFindHide,
            EditableCapturePolicy::BypassInEditable,
            context
        ));
        assert!(shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::BypassInEditable,
            context
        ));
    }

    #[test]
    fn browser_find_active_exception_is_limited_to_navigation_shortcuts() {
        assert!(shortcut_allowed_while_find_active(
            ShortcutCommand::SurfaceFindNext
        ));
        assert!(shortcut_allowed_while_find_active(
            ShortcutCommand::SurfaceFindPrevious
        ));
        assert!(shortcut_allowed_while_find_active(
            ShortcutCommand::SurfaceFindHide
        ));
        assert!(!shortcut_allowed_while_find_active(
            ShortcutCommand::SurfaceFind
        ));
    }

    #[test]
    fn open_browser_in_split_does_not_require_an_existing_browser_target() {
        assert!(!browser_command_requires_existing_target(
            ShortcutCommand::OpenBrowserInSplit
        ));
        assert!(browser_command_requires_existing_target(
            ShortcutCommand::BrowserReload
        ));
    }

    #[test]
    fn workspace_drop_layout_path_prefers_deterministic_startmost_leaf() {
        let layout = LayoutNodeState::Split(SplitState {
            orientation: SplitOrientation::Horizontal,
            ratio: 0.5,
            start: Box::new(LayoutNodeState::Split(SplitState {
                orientation: SplitOrientation::Vertical,
                ratio: 0.5,
                start: Box::new(LayoutNodeState::Pane(PaneState::fallback(Some("/a")))),
                end: Box::new(LayoutNodeState::Pane(PaneState::fallback(Some("/b")))),
            })),
            end: Box::new(LayoutNodeState::Pane(PaneState::fallback(Some("/c")))),
        });

        assert_eq!(workspace_drop_layout_path(&layout), vec![true, true]);
    }

    #[test]
    fn next_active_workspace_index_preserves_current_active_workspace() {
        let remaining = ["source-b", "destination", "other"];
        assert_eq!(
            next_active_workspace_index(&remaining, Some("destination"), 0),
            1
        );
    }

    #[test]
    fn next_active_workspace_index_falls_back_to_removed_slot_when_active_is_gone() {
        let remaining = ["left", "right"];
        assert_eq!(next_active_workspace_index(&remaining, Some("gone"), 1), 1);
    }

    #[test]
    fn tab_drag_workspace_seed_uses_terminal_cwd_for_folder_path() {
        let seed = tab_drag_workspace_seed(
            WorkspaceSeedSource {
                workspace_cwd: Some("/workspace".to_string()),
                workspace_folder_path: Some("/workspace".to_string()),
            },
            "Project Shell",
            Some("/project".to_string()),
        );

        assert_eq!(seed.name, "Project Shell");
        assert_eq!(seed.cwd.as_deref(), Some("/project"));
        assert_eq!(seed.folder_path.as_deref(), Some("/project"));
    }

    #[test]
    fn tab_drag_workspace_seed_uses_workspace_directory_for_non_terminal_tab() {
        let seed = tab_drag_workspace_seed(
            WorkspaceSeedSource {
                workspace_cwd: Some("/workspace-cwd".to_string()),
                workspace_folder_path: Some("/workspace-folder".to_string()),
            },
            "Browser",
            None,
        );

        assert_eq!(seed.name, "Browser");
        assert_eq!(seed.cwd.as_deref(), Some("/workspace-folder"));
        assert_eq!(seed.folder_path.as_deref(), Some("/workspace-folder"));
    }

    #[test]
    fn workspace_path_visibility_requires_path_and_enabled_setting() {
        assert!(workspace_path_visible(Some("/workspace"), true));
        assert!(!workspace_path_visible(Some("/workspace"), false));
        assert!(!workspace_path_visible(None, true));
    }

    #[test]
    #[ignore = "requires GTK; exercised by xvfb-smoke-test.sh"]
    fn hidden_workspace_path_does_not_reserve_sidebar_row_height() {
        gtk::init().expect("initialize GTK");
        let display = gtk::gdk::Display::default().expect("GTK display");
        let provider = gtk::CssProvider::new();
        provider.load_from_data(&super::build_window_css(1.0));
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let (hidden_path_row, _, _, _, _, path_label, _) =
            super::build_sidebar_row("Workspace", Some("/workspace"), false);
        let (no_path_row, ..) = super::build_sidebar_row("Workspace", None, true);
        let row_height = |row: &gtk::ListBoxRow| row.measure(gtk::Orientation::Vertical, -1).0;
        let no_path_height = row_height(&no_path_row);

        assert_eq!(
            row_height(&hidden_path_row),
            no_path_height,
            "a hidden path row should take no more space than a workspace without a path"
        );
        super::set_workspace_path_row_visibility(&path_label, Some("/workspace"), true);
        assert!(
            row_height(&hidden_path_row) > no_path_height,
            "a visible path should add its own row height"
        );
        super::set_workspace_path_row_visibility(&path_label, Some("/workspace"), false);
        assert_eq!(
            row_height(&hidden_path_row),
            no_path_height,
            "hiding the path again should collapse the row immediately"
        );
    }

    #[test]
    fn workspace_folder_path_input_expands_home_and_relative_paths() {
        let home = std::path::Path::new("/home/tester");
        let current = std::path::Path::new("/tmp/current");

        assert_eq!(
            workspace_folder_path_from_input("~/project", Some(home), Some(current)).unwrap(),
            std::path::PathBuf::from("/home/tester/project")
        );
        assert_eq!(
            workspace_folder_path_from_input("relative", Some(home), Some(current)).unwrap(),
            std::path::PathBuf::from("/tmp/current/relative")
        );
    }

    #[test]
    fn initial_workspace_uses_home_with_a_terminal_fallback() {
        let workspace = initial_workspace_state(
            Some(std::path::Path::new("/home/tester")),
            Some(std::path::Path::new("/tmp/current")),
        );

        assert_eq!(workspace.name, "tester");
        assert_eq!(workspace.cwd.as_deref(), Some("/home/tester"));
        assert_eq!(workspace.folder_path.as_deref(), Some("/home/tester"));
        let LayoutNodeState::Pane(pane) = workspace.layout else {
            panic!("initial workspace must contain a terminal pane");
        };
        assert_eq!(pane.tabs.len(), 1);
    }

    #[test]
    fn workspace_path_shortens_only_the_home_folder_itself() {
        let home = Some(std::path::Path::new("/home/al"));
        for (path, shown) in [
            ("/home/al", "~"),
            ("/home/al/src/app", "~/src/app"),
            ("/home/alice/src", "/home/alice/src"),
            ("/srv", "/srv"),
        ] {
            assert_eq!(super::abbreviate_path(path, home), shown);
        }
        assert_eq!(super::abbreviate_path("/home/al", None), "/home/al");
    }

    #[test]
    fn workspace_folder_path_input_rejects_empty_value() {
        assert_eq!(
            workspace_folder_path_from_input("  ", None, None).unwrap_err(),
            "Enter a folder path"
        );
    }

    #[test]
    fn workspace_folder_validation_accepts_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let selection =
            validate_workspace_folder_input_with_dirs(dir.path().to_str().unwrap(), None, None)
                .unwrap();

        assert_eq!(selection.path_text, dir.path().to_string_lossy());
        assert_eq!(
            selection.name,
            dir.path().file_name().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn workspace_folder_validation_rejects_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-folder");
        std::fs::write(&file, "content").unwrap();

        let error = validate_workspace_folder_input_with_dirs(file.to_str().unwrap(), None, None)
            .unwrap_err();

        assert!(error.ends_with(" is not a folder"));
    }

    #[test]
    fn find_leaf_pane_descends_into_non_pane_boxes() {
        use gtk4::prelude::{BoxExt, Cast, WidgetExt};

        // GTK widget tests need a display. Skip silently on headless CI.
        if gtk4::init().is_err() {
            return;
        }

        let make_pane = || {
            let pane = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
            header.add_css_class("limux-pane-header");
            pane.append(&header);
            pane
        };

        // A plain Box wrapping a single child simulates a SplitTreeContainer bin.
        let bin = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let inner_pane = make_pane();
        bin.append(&inner_pane);

        let leaf = find_leaf_pane(&bin.upcast(), gtk4::Orientation::Horizontal, true);
        assert_eq!(
            leaf,
            inner_pane.clone().upcast::<gtk4::Widget>(),
            "find_leaf_pane should descend through a non-pane Box"
        );

        // A Box that is a pane widget should be returned as-is.
        let pane = make_pane();

        let leaf = find_leaf_pane(&pane.clone().upcast(), gtk4::Orientation::Horizontal, true);
        assert_eq!(
            leaf,
            pane.clone().upcast::<gtk4::Widget>(),
            "find_leaf_pane should treat a pane Box as a leaf"
        );

        // A Paned should descend to its actual leaf.
        let paned = gtk4::Paned::new(gtk4::Orientation::Horizontal);
        let left_pane = make_pane();
        paned.set_start_child(Some(&left_pane));
        paned.set_end_child(Some(&make_pane()));

        let leaf = find_leaf_pane(&paned.upcast(), gtk4::Orientation::Horizontal, true);
        assert_eq!(
            leaf,
            left_pane.clone().upcast::<gtk4::Widget>(),
            "find_leaf_pane should descend through a Paned to its leaf"
        );
    }

    #[test]
    fn tail_lines_preserves_trailing_newline_and_slices_tail() {
        assert_eq!(super::tail_lines("", 5), "");
        assert_eq!(super::tail_lines("alpha\nbeta\ngamma\n", 0), "");
        assert_eq!(
            super::tail_lines("alpha\nbeta\ngamma\n", 2),
            "beta\ngamma\n"
        );
        assert_eq!(super::tail_lines("alpha\nbeta\ngamma", 2), "beta\ngamma");
        assert_eq!(super::tail_lines("alpha\nbeta", 10), "alpha\nbeta");
    }

    #[test]
    fn pane_list_payload_from_summaries_preserves_swapped_leaf_order_and_indices() {
        use crate::pane;

        let payload = super::pane_list_payload_from_summaries(
            vec![
                pane::PaneSummary {
                    pane_id: 2,
                    surface_count: 1,
                    active_surface_id: Some("2:tab-b".to_string()),
                },
                pane::PaneSummary {
                    pane_id: 1,
                    surface_count: 2,
                    active_surface_id: Some("1:tab-a".to_string()),
                },
            ],
            Some(2),
        );
        let panes = payload["panes"].as_array().expect("panes array");
        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0]["pane_id"], "2");
        assert_eq!(panes[0]["pane_ref"], "pane:2");
        assert_eq!(panes[0]["index"], 0);
        assert_eq!(panes[0]["focused"], true);
        assert_eq!(panes[1]["pane_id"], "1");
        assert_eq!(panes[1]["pane_ref"], "pane:1");
        assert_eq!(panes[1]["index"], 1);
        assert_eq!(panes[1]["focused"], false);
    }

    #[test]
    #[ignore = "requires GTK; exercised by xvfb-smoke-test.sh"]
    fn swapped_split_node_panes_report_swapped_order_and_indices() {
        use crate::app_config::AppConfig;
        use crate::pane;
        use crate::shortcut_config::default_shortcuts;
        use crate::split_tree::SplitNode;
        use gtk4::prelude::Cast;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        if gtk4::init().is_err() {
            return;
        }
        let shortcuts = Rc::new(default_shortcuts());
        let make_callbacks = || {
            let shortcuts = shortcuts.clone();
            let config = Rc::new(RefCell::new(AppConfig::default()));
            Rc::new(pane::PaneCallbacks {
                workspace_id: "window-swap-test".to_string(),
                autostart_command: Rc::default(),
                suppress_next_autostart: Cell::new(false),
                initial_command: RefCell::new(None),
                on_split: Box::new(|_, _| {}),
                on_close_pane: Box::new(|_| {}),
                on_bell: Box::new(|_, _, _| {}),
                on_desktop_notification: Box::new(|_, _, _, _, _| {}),
                on_open_browser_here: Box::new(|_| {}),
                on_open_url_in_browser: Box::new(|_, _| {}),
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

        let first: gtk4::Widget =
            pane::create_pane(make_callbacks(), shortcuts.clone(), None, None, true).upcast();
        let second: gtk4::Widget =
            pane::create_pane(make_callbacks(), shortcuts, None, None, true).upcast();
        let first_id = pane::pane_summary_for_widget(&first).unwrap().pane_id;
        let second_id = pane::pane_summary_for_widget(&second).unwrap().pane_id;

        let mut tree = SplitNode::Split {
            orientation: gtk4::Orientation::Horizontal,
            ratio: Rc::new(RefCell::new(0.5)),
            left: Box::new(SplitNode::Leaf {
                pane_widget: first.clone(),
            }),
            right: Box::new(SplitNode::Leaf {
                pane_widget: second.clone(),
            }),
        };
        assert!(tree.swap_panes(&first, &second));

        let mut leaf_widgets = Vec::new();
        tree.collect_panes(&mut leaf_widgets);
        let summaries = pane::pane_summaries_for_widgets(&leaf_widgets);
        let payload = super::pane_list_payload_from_summaries(summaries, Some(second_id));
        let panes = payload["panes"].as_array().unwrap();
        assert_eq!(panes[0]["pane_id"], second_id.to_string());
        assert_eq!(panes[0]["index"], 0);
        assert_eq!(panes[1]["pane_id"], first_id.to_string());
        assert_eq!(panes[1]["index"], 1);

        pane::retire_pane(&first);
        pane::retire_pane(&second);
    }

    #[test]
    fn workspace_pane_focus_history_seeds_initial_focus_and_toggles_last_pane() {
        use std::collections::HashMap;

        let mut current = HashMap::new();
        let mut last = HashMap::new();

        // Initial unseeded focus(pane 2) with seeded pane 1 (e.g. freshly restored session).
        super::record_pane_focus_history(&mut current, &mut last, "ws-1", 2, Some(1));
        assert_eq!(current.get("ws-1"), Some(&2));
        assert_eq!(last.get("ws-1"), Some(&1));

        // Immediate last_pane before deferred GTK focus moves off pane 1 must still
        // see current == 2 from synchronous tracking and switch back to pane 1.
        let (cur, target) = super::resolve_last_pane_target(&current, &last, "ws-1", Some(1));
        assert_eq!(cur, Some(2));
        assert_eq!(target, Some(1));
        super::record_pane_focus_history(&mut current, &mut last, "ws-1", 1, cur);
        assert_eq!(current.get("ws-1"), Some(&1));
        assert_eq!(last.get("ws-1"), Some(&2));

        // Second last_pane switches back to pane 2.
        let (cur2, target2) = super::resolve_last_pane_target(&current, &last, "ws-1", Some(1));
        assert_eq!(cur2, Some(1));
        assert_eq!(target2, Some(2));
        super::record_pane_focus_history(&mut current, &mut last, "ws-1", 2, cur2);
        assert_eq!(current.get("ws-1"), Some(&2));
        assert_eq!(last.get("ws-1"), Some(&1));
    }

    #[test]
    fn window_controls_visibility_honors_ssd_hidden_and_gtk_decoration_layout() {
        use super::{resolve_window_controls_visibility, WindowControlsVisibility};
        use crate::app_config::WindowControlsSide;

        // KWin SSD and explicit Hidden always hide all three buttons.
        assert_eq!(
            resolve_window_controls_visibility(
                true,
                WindowControlsSide::Right,
                Some("menu:minimize,maximize,close")
            ),
            WindowControlsVisibility {
                minimize: false,
                maximize: false,
                close: false,
            }
        );
        assert_eq!(
            resolve_window_controls_visibility(
                false,
                WindowControlsSide::Hidden,
                Some("menu:minimize,maximize,close")
            ),
            WindowControlsVisibility {
                minimize: false,
                maximize: false,
                close: false,
            }
        );

        // Omarchy / Hyprland sets button-layout to ":" -> hide all buttons automatically.
        assert_eq!(
            resolve_window_controls_visibility(false, WindowControlsSide::Right, Some(":")),
            WindowControlsVisibility {
                minimize: false,
                maximize: false,
                close: false,
            }
        );

        // Stock GNOME ":close" shows only close; missing layout defaults to all three.
        assert_eq!(
            resolve_window_controls_visibility(false, WindowControlsSide::Right, Some(":close")),
            WindowControlsVisibility {
                minimize: false,
                maximize: false,
                close: true,
            }
        );
        assert_eq!(
            resolve_window_controls_visibility(false, WindowControlsSide::Left, None),
            WindowControlsVisibility {
                minimize: true,
                maximize: true,
                close: true,
            }
        );
    }

    #[test]
    fn desktop_notification_routes_stay_bounded_and_evict_oldest() {
        let mut routes = std::collections::HashMap::new();
        let mut order = std::collections::VecDeque::new();
        for id in 1..=300u32 {
            super::record_desktop_notification_route(
                &mut routes,
                &mut order,
                id,
                super::DesktopNotificationRoute {
                    target: super::DesktopNotificationTarget {
                        workspace_id: format!("ws-{id}"),
                        pane_id: None,
                        tab_id: None,
                    },
                    activation_token: None,
                },
            );
        }
        assert_eq!(routes.len(), 256);
        assert_eq!(order.len(), 256);
        assert!(!routes.contains_key(&1));
        assert!(!routes.contains_key(&44));
        assert!(routes.contains_key(&45));
        assert!(routes.contains_key(&300));
    }
}

#[cfg(test)]
#[path = "ssh_launch_tests.rs"]
mod ssh_launch_tests;

#[cfg(test)]
#[path = "tab_move_tests.rs"]
mod tab_move_tests;

#[cfg(test)]
#[path = "window_state_tests.rs"]
mod window_state_tests;

#[cfg(test)]
#[path = "pane_create_tests.rs"]
mod pane_create_tests;

#[cfg(test)]
#[path = "pane_close_tests.rs"]
mod pane_close_tests;

#[cfg(test)]
#[path = "terminal_font_tests.rs"]
mod terminal_font_tests;

#[cfg(test)]
#[path = "session_save_tests.rs"]
mod session_save_tests;

#[cfg(test)]
#[path = "sidebar_group_tests.rs"]
mod sidebar_group_tests;

#[cfg(test)]
#[path = "eager_restore_tests.rs"]
mod eager_restore_tests;

#[cfg(test)]
#[path = "gui_hook_tests.rs"]
mod gui_hook_tests;
