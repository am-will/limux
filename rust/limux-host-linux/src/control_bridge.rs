//! Bridge the limux control socket onto the GTK host state.

use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use gtk::glib;
use gtk4 as gtk;
use limux_control::auth::{self, SocketControlMode};
use limux_control::request_io::{self, read_request_frame};
use limux_control::socket_path::{
    bind_listener_with_policy, has_explicit_socket_env, remove_owned_socket, resolve_socket_path,
    BoundSocketListener, SocketBindPolicy, SocketMode,
};
use limux_protocol::{parse_v1_command_envelope, V2Request, V2Response};
use serde_json::{json, Map, Value};

use crate::gui_hooks::{GuiHookEvent, GuiHookUpdate};
use crate::workspace_color::WorkspaceColor;

const METHODS: &[&str] = &limux_protocol::methods::GTK_BRIDGE_COMMAND_NAMES;

const PARSE_ERROR_CODE: i64 = -32700;
const INVALID_PARAMS_CODE: i64 = -32602;
const UNKNOWN_METHOD_CODE: i64 = -32601;
const INTERNAL_ERROR_CODE: i64 = -32603;
const NOT_FOUND_CODE: i64 = -32004;
const CONFLICT_CODE: i64 = -32009;

const REPLY_DEADLINE: Duration = Duration::from_secs(5);

pub(crate) type BridgeResult = Result<Value, BridgeError>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspaceTarget {
    Active,
    Handle(String),
    Name(String),
    Index(usize),
}

/// A sidebar workspace group request. A group is named by id (the `group:`
/// prefix is optional) or by its exact name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GroupRequest {
    List,
    Create {
        name: Option<String>,
        color: Option<WorkspaceColor>,
        workspaces: Vec<WorkspaceTarget>,
    },
    Rename {
        group: String,
        name: String,
    },
    SetColor {
        group: String,
        color: WorkspaceColor,
    },
    SetCollapsed {
        group: String,
        collapsed: bool,
    },
    Delete {
        group: String,
    },
    /// Move a workspace into a group, or out of its group with `None`.
    SetWorkspaceGroup {
        target: WorkspaceTarget,
        group: Option<String>,
    },
}

/// Read or change the GUI hooks in the app settings.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GuiHookRequest {
    List,
    Set {
        event: GuiHookEvent,
        update: GuiHookUpdate,
    },
    Clear {
        event: GuiHookEvent,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PaneCreateDirection {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PaneCreateType {
    Terminal,
    Browser,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BrowserControlAction {
    Navigate { url: String },
    GetUrl,
    Back,
    Forward,
    Reload,
}

/// Parser-level contract for the live-GTK `pane.create` route.
///
/// Request fields accepted by the bridge:
/// - `workspace_id`/`id`, `name`, or `index` target the workspace. Raw
///   handles and `workspace:<id>` refs are accepted and preserved for the GTK
///   layer to resolve.
/// - `surface_id` and `pane_id` identify the source pane. Raw handles and
///   `surface:<id>`/`pane:<id>` refs are accepted. Later GTK work resolves
///   precedence as explicit surface, explicit pane, then safe workspace-local
///   fallback.
/// - `direction` is one of `left|right|up|down`, defaulting to `right`.
/// - `type` is one of `terminal|browser`, defaulting to `terminal`.
/// - `command` is a terminal-only host extension: the host injects it into the
///   newly-created surface after creation. The standalone core dispatcher may
///   accept the field for compatibility but does not launch a process.
/// - `url` is an optional browser-only initial URI.
///
/// Responses keep the existing core/CLI field names: `pane_id`, `pane_ref`,
/// `surface_id`, and `surface_ref`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreatePaneRequest {
    pub target: WorkspaceTarget,
    pub source_pane_id: Option<String>,
    pub source_surface_id: Option<String>,
    pub direction: PaneCreateDirection,
    pub pane_type: PaneCreateType,
    pub command: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug)]
pub enum ControlCommand {
    Identify {
        caller: Option<Value>,
        reply: mpsc::Sender<BridgeResult>,
    },
    ActivateWindow {
        activation_token: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    SaveSession {
        reply: mpsc::Sender<BridgeResult>,
    },
    CurrentWorkspace {
        reply: mpsc::Sender<BridgeResult>,
    },
    ListWorkspaces {
        reply: mpsc::Sender<BridgeResult>,
    },
    ListPanes {
        target: WorkspaceTarget,
        reply: mpsc::Sender<BridgeResult>,
    },
    ListPaneSurfaces {
        target: WorkspaceTarget,
        pane_id: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    CreatePane {
        request: CreatePaneRequest,
        reply: mpsc::Sender<BridgeResult>,
    },
    SwapPanes {
        target: WorkspaceTarget,
        first_pane_id: String,
        second_pane_id: String,
        reply: mpsc::Sender<BridgeResult>,
    },
    BreakPane {
        target: WorkspaceTarget,
        pane_hint: Option<String>,
        surface_hint: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    JoinPane {
        target: WorkspaceTarget,
        source_pane_id: Option<String>,
        source_surface_id: Option<String>,
        target_pane_id: String,
        reply: mpsc::Sender<BridgeResult>,
    },
    LastPane {
        target: WorkspaceTarget,
        reply: mpsc::Sender<BridgeResult>,
    },
    ResizePane {
        target: WorkspaceTarget,
        pane_id: String,
        direction: PaneCreateDirection,
        amount: u64,
        reply: mpsc::Sender<BridgeResult>,
    },
    ListSurfaces {
        target: WorkspaceTarget,
        reply: mpsc::Sender<BridgeResult>,
    },
    SurfaceHealth {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    ReadSurfaceText {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        scrollback: bool,
        lines: Option<usize>,
        reply: mpsc::Sender<BridgeResult>,
    },
    ClearSurfaceHistory {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    CreateWorkspace {
        name: Option<String>,
        cwd: Option<String>,
        command: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    SelectWorkspace {
        target: WorkspaceTarget,
        reply: mpsc::Sender<BridgeResult>,
    },
    RelativeWorkspace {
        delta: i32,
        reply: mpsc::Sender<BridgeResult>,
    },
    LastWorkspace {
        reply: mpsc::Sender<BridgeResult>,
    },
    RenameWorkspace {
        target: WorkspaceTarget,
        title: String,
        reply: mpsc::Sender<BridgeResult>,
    },
    SetWorkspaceColor {
        target: WorkspaceTarget,
        color: Option<WorkspaceColor>,
        reply: mpsc::Sender<BridgeResult>,
    },
    CloseWorkspace {
        target: WorkspaceTarget,
        reply: mpsc::Sender<BridgeResult>,
    },
    WorkspaceGroup {
        request: GroupRequest,
        reply: mpsc::Sender<BridgeResult>,
    },
    GuiHook {
        request: GuiHookRequest,
        reply: mpsc::Sender<BridgeResult>,
    },
    SendText {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        text: String,
        reply: mpsc::Sender<BridgeResult>,
    },
    SendKey {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        key: String,
        reply: mpsc::Sender<BridgeResult>,
    },
    /// Open a new tab (surface) inside an existing pane.
    CreateSurface {
        target: WorkspaceTarget,
        pane_hint: Option<String>,
        browser: bool,
        url: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    /// Close a single surface (tab). The only sub-workspace teardown there is.
    CloseSurface {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    /// Make a surface the active tab of its pane.
    FocusSurface {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    /// Move keyboard focus to a pane.
    FocusPane {
        target: WorkspaceTarget,
        pane_hint: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    /// Act on a tab: `rename`, `pin`, `unpin`, `close`, `select`.
    TabAction {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        action: String,
        title: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    BrowserOpenSplit {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        url: Option<String>,
        reply: mpsc::Sender<BridgeResult>,
    },
    BrowserAction {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        action: BrowserControlAction,
        reply: mpsc::Sender<BridgeResult>,
    },
    /// Post a desktop-style notification into the sidebar + toast overlay.
    /// `target` chooses the workspace; `surface_hint` identifies the tab when available.
    CreateNotification {
        target: WorkspaceTarget,
        surface_hint: Option<String>,
        title: String,
        subtitle: String,
        body: String,
        reply: mpsc::Sender<BridgeResult>,
    },
}

impl ControlCommand {
    /// The workspace this request acts on. Group requests take handles only.
    pub fn workspace_target(&self) -> Option<&WorkspaceTarget> {
        match self {
            Self::CreatePane { request, .. } => Some(&request.target),
            Self::ListPanes { target, .. }
            | Self::ListPaneSurfaces { target, .. }
            | Self::SwapPanes { target, .. }
            | Self::BreakPane { target, .. }
            | Self::JoinPane { target, .. }
            | Self::LastPane { target, .. }
            | Self::ResizePane { target, .. }
            | Self::ListSurfaces { target, .. }
            | Self::SurfaceHealth { target, .. }
            | Self::ReadSurfaceText { target, .. }
            | Self::ClearSurfaceHistory { target, .. }
            | Self::SelectWorkspace { target, .. }
            | Self::RenameWorkspace { target, .. }
            | Self::SetWorkspaceColor { target, .. }
            | Self::CloseWorkspace { target, .. }
            | Self::SendText { target, .. }
            | Self::SendKey { target, .. }
            | Self::CreateSurface { target, .. }
            | Self::CloseSurface { target, .. }
            | Self::FocusSurface { target, .. }
            | Self::FocusPane { target, .. }
            | Self::TabAction { target, .. }
            | Self::BrowserOpenSplit { target, .. }
            | Self::BrowserAction { target, .. }
            | Self::CreateNotification { target, .. } => Some(target),
            Self::Identify { .. }
            | Self::ActivateWindow { .. }
            | Self::SaveSession { .. }
            | Self::CurrentWorkspace { .. }
            | Self::ListWorkspaces { .. }
            | Self::CreateWorkspace { .. }
            | Self::RelativeWorkspace { .. }
            | Self::LastWorkspace { .. }
            | Self::WorkspaceGroup { .. }
            | Self::GuiHook { .. } => None,
        }
    }

    pub fn respond(self, result: BridgeResult) {
        match self {
            Self::Identify { reply, .. }
            | Self::ActivateWindow { reply, .. }
            | Self::SaveSession { reply }
            | Self::CurrentWorkspace { reply }
            | Self::ListWorkspaces { reply }
            | Self::ListPanes { reply, .. }
            | Self::ListPaneSurfaces { reply, .. }
            | Self::CreatePane { reply, .. }
            | Self::SwapPanes { reply, .. }
            | Self::BreakPane { reply, .. }
            | Self::JoinPane { reply, .. }
            | Self::LastPane { reply, .. }
            | Self::ResizePane { reply, .. }
            | Self::ListSurfaces { reply, .. }
            | Self::SurfaceHealth { reply, .. }
            | Self::ReadSurfaceText { reply, .. }
            | Self::ClearSurfaceHistory { reply, .. }
            | Self::CreateWorkspace { reply, .. }
            | Self::SelectWorkspace { reply, .. }
            | Self::RelativeWorkspace { reply, .. }
            | Self::LastWorkspace { reply }
            | Self::RenameWorkspace { reply, .. }
            | Self::SetWorkspaceColor { reply, .. }
            | Self::CloseWorkspace { reply, .. }
            | Self::WorkspaceGroup { reply, .. }
            | Self::GuiHook { reply, .. }
            | Self::SendText { reply, .. }
            | Self::SendKey { reply, .. }
            | Self::CreateSurface { reply, .. }
            | Self::CloseSurface { reply, .. }
            | Self::FocusSurface { reply, .. }
            | Self::FocusPane { reply, .. }
            | Self::TabAction { reply, .. }
            | Self::BrowserOpenSplit { reply, .. }
            | Self::BrowserAction { reply, .. }
            | Self::CreateNotification { reply, .. } => {
                let _ = reply.send(result);
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BridgeError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl BridgeError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS_CODE, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(NOT_FOUND_CODE, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(CONFLICT_CODE, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR_CODE, message)
    }
}

fn normalize_wire_request(mut request: V2Request) -> V2Request {
    if let Some(canonical) = limux_protocol::methods::canonical_wire_method_name(&request.method) {
        if request.method != canonical {
            request.method = canonical.to_string();
        }
    }
    request
}

fn parse_request(input: &str) -> Result<V2Request, BridgeError> {
    if let Ok(request) = serde_json::from_str::<V2Request>(input) {
        return Ok(normalize_wire_request(request));
    }

    match parse_v1_command_envelope(input) {
        Ok(v1) => Ok(normalize_wire_request(v1.into_v2_request(None))),
        Err(error) => Err(BridgeError::new(
            PARSE_ERROR_CODE,
            format!("invalid request payload: {error}"),
        )
        .with_data(json!({ "raw": input }))),
    }
}

fn params_object(params: &Value) -> Result<&Map<String, Value>, BridgeError> {
    params
        .as_object()
        .ok_or_else(|| BridgeError::invalid_params("params must be a JSON object"))
}

fn optional_string(params: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        params
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    })
}

fn optional_handle(
    params: &Map<String, Value>,
    keys: &[&str],
) -> Result<Option<String>, BridgeError> {
    for key in keys {
        let Some(value) = params.get(*key) else {
            continue;
        };
        match value {
            Value::Null => {}
            Value::String(raw) => {
                let handle = raw.trim();
                if !handle.is_empty() {
                    return Ok(Some(handle.to_string()));
                }
            }
            Value::Number(number) => {
                let id = number.as_u64().ok_or_else(|| {
                    BridgeError::invalid_params(format!(
                        "{key} must be a non-negative integer or ref handle"
                    ))
                })?;
                return Ok(Some(id.to_string()));
            }
            _ => {
                return Err(BridgeError::invalid_params(format!(
                    "{key} must be a non-negative integer or ref handle"
                )));
            }
        }
    }
    Ok(None)
}

/// A supplied terminal target must remain explicit, including malformed empty
/// handles. Dropping it would redirect input to the active or first terminal.
fn optional_surface_handle(
    params: &Map<String, Value>,
    keys: &[&str],
) -> Result<Option<String>, BridgeError> {
    for key in keys {
        if params.get(*key).is_none_or(Value::is_null) {
            continue;
        }
        let handle = optional_ref_handle(params, &[*key], "surface:")?;
        return handle
            .filter(|value| !value.trim().is_empty())
            .map(|value| Some(value.trim().to_string()))
            .ok_or_else(|| BridgeError::invalid_params(format!("{key} must not be empty")));
    }
    Ok(None)
}

fn optional_ref_handle(
    params: &Map<String, Value>,
    keys: &[&str],
    prefix: &str,
) -> Result<Option<String>, BridgeError> {
    optional_handle(params, keys).map(|handle| {
        handle.map(|handle| {
            handle
                .strip_prefix(prefix)
                .unwrap_or(handle.as_str())
                .to_string()
        })
    })
}

fn optional_index(params: &Map<String, Value>, key: &str) -> Result<Option<usize>, BridgeError> {
    let Some(value) = params.get(key) else {
        return Ok(None);
    };

    if let Some(index) = value.as_u64() {
        return Ok(Some(index as usize));
    }

    Err(BridgeError::invalid_params(format!(
        "{key} must be a non-negative integer"
    )))
}

fn optional_explicit_handle(
    params: &Map<String, Value>,
    keys: &[&str],
    prefix: &str,
) -> Result<Option<String>, BridgeError> {
    let mut selected = None;
    for key in keys {
        if !params.contains_key(*key) {
            continue;
        }
        let handle = optional_ref_handle(params, &[*key], prefix)?
            .filter(|handle| !handle.trim().is_empty())
            .ok_or_else(|| {
                BridgeError::invalid_params(format!("{key} must not be empty or null"))
            })?;
        if selected.is_none() {
            selected = Some(handle);
        }
    }
    Ok(selected)
}

fn parse_lifecycle_workspace_target(
    params: &Map<String, Value>,
) -> Result<WorkspaceTarget, BridgeError> {
    optional_explicit_handle(params, &["workspace_id", "id"], "workspace:")?;
    if let Some(name) = params.get("name") {
        if name.as_str().is_none_or(|name| name.trim().is_empty()) {
            return Err(BridgeError::invalid_params(
                "name must be a non-empty string",
            ));
        }
    }
    optional_index(params, "index")?;
    parse_optional_workspace_target(params, true)
}

/// The workspace to change. An empty or null id, such as an unset shell variable,
/// must not become the active workspace, and neither must a name, which these
/// requests do not resolve. `workspace.rename` takes its title as `name`.
fn parse_changed_workspace_target(
    params: &Map<String, Value>,
    method: &str,
) -> Result<WorkspaceTarget, BridgeError> {
    optional_explicit_handle(params, &["workspace_id", "id"], "workspace:")?;
    let target = parse_optional_workspace_target(params, false)?;
    if target == WorkspaceTarget::Active
        && method != "workspace.rename"
        && params.contains_key("name")
    {
        return Err(BridgeError::invalid_params(format!(
            "{method} takes workspace_id/id or index, not name"
        )));
    }
    Ok(target)
}

fn optional_tab_handle(params: &Map<String, Value>) -> Result<Option<String>, BridgeError> {
    let mut selected = None;
    for key in ["surface_id", "tab_id"] {
        if let Some(handle) = optional_explicit_handle(params, &[key], "surface:")? {
            let handle = handle.strip_prefix("tab:").unwrap_or(&handle).trim();
            if handle.is_empty() {
                return Err(BridgeError::invalid_params(format!(
                    "{key} must not be empty"
                )));
            }
            if selected.is_none() {
                selected = Some(handle.to_string());
            }
        }
    }
    Ok(selected)
}

fn validate_browser_url(raw: &str) -> Result<String, BridgeError> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(BridgeError::invalid_params(
            "url must be a non-empty string",
        ));
    }
    if url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(BridgeError::invalid_params(
            "url must be an absolute URI without control characters",
        ));
    }
    let uri = glib::Uri::parse(url, glib::UriFlags::NONE)
        .map_err(|_| BridgeError::invalid_params("url must be an absolute URI"))?;
    if matches!(uri.scheme().as_str(), "http" | "https")
        && uri.host().is_none_or(|host| host.is_empty())
    {
        return Err(BridgeError::invalid_params("url must be an absolute URI"));
    }
    Ok(url.to_string())
}

fn optional_browser_url(params: &Map<String, Value>) -> Result<Option<String>, BridgeError> {
    match params.get("url") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => validate_browser_url(raw).map(Some),
        Some(_) => Err(BridgeError::invalid_params(
            "url must be a non-empty string",
        )),
    }
}

fn parse_surface_kind(params: &Map<String, Value>) -> Result<(bool, Option<String>), BridgeError> {
    let mut browser = None;
    for key in ["type", "kind"] {
        let Some(value) = params.get(key) else {
            continue;
        };
        let parsed = match value.as_str().map(str::to_ascii_lowercase).as_deref() {
            Some("terminal") => false,
            Some("browser") => true,
            _ => {
                return Err(BridgeError::invalid_params(format!(
                    "{key} must be terminal or browser"
                )))
            }
        };
        if browser.is_some_and(|previous| previous != parsed) {
            return Err(BridgeError::invalid_params("type and kind must agree"));
        }
        browser = Some(parsed);
    }
    if matches!(params.get("url"), Some(Value::Null)) {
        return Err(BridgeError::invalid_params(
            "url must be a non-empty string",
        ));
    }
    let url = optional_browser_url(params)?;
    if browser == Some(false) && url.is_some() {
        return Err(BridgeError::invalid_params(
            "url requires a browser surface",
        ));
    }
    Ok((browser.unwrap_or(url.is_some()), url))
}

fn looks_like_workspace_handle(raw: &str) -> bool {
    let raw = raw.trim();
    raw.starts_with("workspace:") || uuid::Uuid::parse_str(raw).is_ok()
}

fn parse_optional_workspace_target(
    params: &Map<String, Value>,
    allow_name: bool,
) -> Result<WorkspaceTarget, BridgeError> {
    for key in ["workspace_id", "id"] {
        let Some(handle) = optional_handle(params, &[key])? else {
            continue;
        };
        // A JSON number is an id. Digits in a string are a name.
        let is_handle = params[key].is_number() || looks_like_workspace_handle(&handle);
        return Ok(if allow_name && !is_handle {
            WorkspaceTarget::Name(handle)
        } else {
            WorkspaceTarget::Handle(handle)
        });
    }
    if allow_name {
        if let Some(name) = optional_string(params, &["name"]) {
            return Ok(WorkspaceTarget::Name(name));
        }
    }
    if let Some(index) = optional_index(params, "index")? {
        return Ok(WorkspaceTarget::Index(index));
    }
    Ok(WorkspaceTarget::Active)
}

/// Read the `color` param of `workspace.set_color`: a palette name, or
/// `"none"` / `null` to clear the colour.
fn parse_workspace_color(
    params: &Map<String, Value>,
) -> Result<Option<WorkspaceColor>, BridgeError> {
    parse_color_param(params, "workspace.set_color", true)
}

/// Read a palette colour param; `allow_none` also accepts `"none"` / `null`.
fn parse_color_param(
    params: &Map<String, Value>,
    method: &str,
    allow_none: bool,
) -> Result<Option<WorkspaceColor>, BridgeError> {
    let name = match params.get("color") {
        None => {
            return Err(BridgeError::invalid_params(format!(
                "{method} requires color"
            )))
        }
        Some(Value::Null) if allow_none => return Ok(None),
        Some(Value::String(name)) => name.trim(),
        Some(_) if allow_none => {
            return Err(BridgeError::invalid_params(format!(
                "{method} color must be a string or null"
            )))
        }
        Some(_) => {
            return Err(BridgeError::invalid_params(format!(
                "{method} color must be a string"
            )))
        }
    };
    if allow_none && name.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    WorkspaceColor::from_name(name).map(Some).ok_or_else(|| {
        BridgeError::invalid_params(format!(
            "unknown color {name:?}; expected one of: {}{}",
            crate::workspace_color::color_names(),
            if allow_none { ", none" } else { "" },
        ))
    })
}

fn required_group(params: &Map<String, Value>, method: &str) -> Result<String, BridgeError> {
    optional_ref_handle(params, &["group_id", "group"], "group:")?
        .ok_or_else(|| BridgeError::invalid_params(format!("{method} requires group_id")))
}

fn parse_group_request(
    method: &str,
    params: &Map<String, Value>,
) -> Result<GroupRequest, BridgeError> {
    match method {
        "workspace.group_list" => Ok(GroupRequest::List),
        "workspace.group_create" => {
            let name = match params.get("name") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) if !name.trim().is_empty() => {
                    Some(name.trim().to_string())
                }
                Some(_) => {
                    return Err(BridgeError::invalid_params(
                        "workspace.group_create name must be a non-empty string",
                    ))
                }
            };
            let color = if params.get("color").is_none_or(Value::is_null) {
                None
            } else {
                parse_color_param(params, method, false)?
            };
            let mut workspaces = Vec::new();
            if let Some(handle) = optional_handle(params, &["workspace_id"])? {
                workspaces.push(WorkspaceTarget::Handle(handle));
            }
            match params.get("workspace_ids") {
                None | Some(Value::Null) => {}
                Some(Value::Array(handles)) => {
                    for handle in handles {
                        let handle = match handle {
                            Value::String(raw) if !raw.trim().is_empty() => raw.trim().to_string(),
                            Value::Number(number) if number.is_u64() => number.to_string(),
                            _ => {
                                return Err(BridgeError::invalid_params(
                                    "workspace_ids must hold workspace handles",
                                ))
                            }
                        };
                        workspaces.push(WorkspaceTarget::Handle(handle));
                    }
                }
                Some(_) => {
                    return Err(BridgeError::invalid_params(
                        "workspace_ids must be an array of workspace handles",
                    ))
                }
            }
            Ok(GroupRequest::Create {
                name,
                color,
                workspaces,
            })
        }
        "workspace.group_rename" => {
            let group = required_group(params, method)?;
            let name = optional_string(params, &["name", "title"]).ok_or_else(|| {
                BridgeError::invalid_params("workspace.group_rename requires name")
            })?;
            Ok(GroupRequest::Rename { group, name })
        }
        "workspace.group_set_color" => {
            let group = required_group(params, method)?;
            let color = parse_color_param(params, method, false)?
                .expect("a colour is required without allow_none");
            Ok(GroupRequest::SetColor { group, color })
        }
        "workspace.group_set_collapsed" => {
            let group = required_group(params, method)?;
            let collapsed = params
                .get("collapsed")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    BridgeError::invalid_params(
                        "workspace.group_set_collapsed requires boolean collapsed",
                    )
                })?;
            Ok(GroupRequest::SetCollapsed { group, collapsed })
        }
        "workspace.group_delete" => Ok(GroupRequest::Delete {
            group: required_group(params, method)?,
        }),
        "workspace.set_group" => {
            let group = match params.get("group_id").or_else(|| params.get("group")) {
                None => {
                    return Err(BridgeError::invalid_params(
                        "workspace.set_group requires group_id or group (null to ungroup)",
                    ))
                }
                Some(Value::Null) => None,
                Some(_) => Some(required_group(params, method)?),
            };
            let target = parse_changed_workspace_target(params, method)?;
            Ok(GroupRequest::SetWorkspaceGroup { target, group })
        }
        _ => Err(BridgeError::new(
            UNKNOWN_METHOD_CODE,
            format!("unknown group method {method}"),
        )),
    }
}

fn parse_gui_hook_request(
    method: &str,
    params: &Map<String, Value>,
) -> Result<GuiHookRequest, BridgeError> {
    if method == "gui_hook.list" {
        return Ok(GuiHookRequest::List);
    }
    let raw_event = optional_string(params, &["event", "hook"])
        .ok_or_else(|| BridgeError::invalid_params(format!("{method} requires event")))?;
    let event = GuiHookEvent::parse(&raw_event).ok_or_else(|| {
        let known: Vec<&str> = GuiHookEvent::ALL
            .iter()
            .map(|event| event.as_str())
            .collect();
        BridgeError::invalid_params(format!(
            "unknown hook event `{raw_event}` (expected {})",
            known.join(" or ")
        ))
    })?;
    if method == "gui_hook.clear" {
        return Ok(GuiHookRequest::Clear { event });
    }
    let flag = |key: &str| match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(BridgeError::invalid_params(format!(
            "{method} {key} must be a boolean"
        ))),
    };
    let command = match params.get("command") {
        None | Some(Value::Null) => None,
        Some(Value::String(command)) if !command.trim().is_empty() => Some(command.clone()),
        Some(_) => {
            return Err(BridgeError::invalid_params(format!(
                "{method} command must be a non-empty string"
            )))
        }
    };
    let update = GuiHookUpdate {
        enabled: flag("enabled")?,
        command,
        show_terminal: flag("show_terminal")?,
        suppress_default: flag("suppress_default")?,
    };
    if update.suppress_default.is_some() && !event.can_skip_default() {
        return Err(BridgeError::invalid_params(format!(
            "the {} hook runs after Limux's action, so it cannot skip it",
            event.as_str()
        )));
    }
    if update == GuiHookUpdate::default() {
        return Err(BridgeError::invalid_params(format!(
            "{method} requires enabled, command, show_terminal or suppress_default"
        )));
    }
    Ok(GuiHookRequest::Set { event, update })
}

fn parse_direction_param(
    params: &Map<String, Value>,
    method: &str,
) -> Result<PaneCreateDirection, BridgeError> {
    match optional_string(params, &["direction"])
        .unwrap_or_else(|| "right".to_string())
        .to_ascii_lowercase()
        .as_str()
    {
        "left" => Ok(PaneCreateDirection::Left),
        "right" => Ok(PaneCreateDirection::Right),
        "up" => Ok(PaneCreateDirection::Up),
        "down" => Ok(PaneCreateDirection::Down),
        _ => Err(BridgeError::invalid_params(format!(
            "{method} direction must be one of left|right|up|down"
        ))),
    }
}

fn parse_create_pane_request(
    params: &Map<String, Value>,
) -> Result<CreatePaneRequest, BridgeError> {
    let direction = parse_direction_param(params, "pane.create")?;

    let pane_type = match optional_string(params, &["type"])
        .unwrap_or_else(|| "terminal".to_string())
        .as_str()
    {
        "terminal" => PaneCreateType::Terminal,
        "browser" => PaneCreateType::Browser,
        _ => {
            return Err(BridgeError::invalid_params(
                "pane.create type must be one of terminal|browser",
            ));
        }
    };

    let command = optional_string(params, &["command"]);
    let url = optional_browser_url(params)?;
    if matches!(pane_type, PaneCreateType::Terminal) && url.is_some() {
        return Err(BridgeError::invalid_params(
            "pane.create url is only supported for browser panes",
        ));
    }
    if matches!(pane_type, PaneCreateType::Browser) && command.is_some() {
        return Err(BridgeError::invalid_params(
            "pane.create command is only supported for terminal panes",
        ));
    }

    Ok(CreatePaneRequest {
        target: parse_optional_workspace_target(params, true)?,
        source_pane_id: optional_ref_handle(params, &["pane_id"], "pane:")?,
        source_surface_id: optional_ref_handle(params, &["surface_id"], "surface:")?,
        direction,
        pane_type,
        command,
        url,
    })
}

fn parse_read_text_options(
    params: &Map<String, Value>,
) -> Result<(bool, Option<usize>), BridgeError> {
    let scrollback = match params.get("scrollback") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(BridgeError::invalid_params("scrollback must be a boolean")),
    };
    let lines = match params.get("lines") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => {
            let count = number
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(|| BridgeError::invalid_params("lines must be a positive integer"))?;
            Some(count)
        }
        Some(_) => {
            return Err(BridgeError::invalid_params(
                "lines must be a positive integer",
            ))
        }
    };
    Ok((scrollback, lines))
}

fn parse_required_workspace_target(
    params: &Map<String, Value>,
    allow_name: bool,
    method: &str,
) -> Result<WorkspaceTarget, BridgeError> {
    let target = parse_optional_workspace_target(params, allow_name)?;
    if matches!(target, WorkspaceTarget::Active) {
        Err(BridgeError::invalid_params(format!(
            "{method} requires workspace_id/id, name, or index"
        )))
    } else {
        Ok(target)
    }
}

/// How far a queued command got, shared by the connection that waits for its
/// reply and the GTK loop that runs it. A caller that was told the command
/// timed out may send it again, so a command must not start after that.
#[derive(Default)]
struct Delivery(AtomicU8);

impl Delivery {
    const QUEUED: u8 = 0;
    const STARTED: u8 = 1;
    const CANCELLED: u8 = 2;

    /// Claim the command to run it. False once its caller gave up.
    fn start(&self) -> bool {
        self.leave_queue(Self::STARTED)
    }

    /// Give up on the command. False if it already started.
    fn cancel(&self) -> bool {
        self.leave_queue(Self::CANCELLED)
    }

    fn leave_queue(&self, next: u8) -> bool {
        self.0
            .compare_exchange(Self::QUEUED, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// Queues a command for the GTK loop, which must claim it before running it.
type Dispatch<'a> = dyn Fn(ControlCommand, &Arc<Delivery>) + 'a;

fn await_reply(
    id: Option<Value>,
    reply: &mpsc::Receiver<BridgeResult>,
    delivery: &Delivery,
    deadline: Duration,
) -> V2Response {
    match reply.recv_timeout(deadline) {
        Ok(Ok(result)) => V2Response::success(id, result),
        Ok(Err(error)) => error_response(id, error),
        Err(_) if delivery.cancel() => {
            error_response(id, BridgeError::internal("control command timed out"))
        }
        Err(_) => error_response(
            id,
            BridgeError::internal("control command timed out; it may still complete"),
        ),
    }
}

fn handle_method(
    id: Option<Value>,
    method: &str,
    params: Value,
    dispatch: &Dispatch<'_>,
) -> V2Response {
    let method = limux_protocol::methods::canonical_wire_method_name(method).unwrap_or(method);
    let params = match params_object(&params) {
        Ok(params) => params,
        Err(error) => return error_response(id, error),
    };

    let queued = match method {
        "system.ping" => return V2Response::success(id, json!({ "pong": true })),
        "system.capabilities" => {
            return V2Response::success(id, json!({ "commands": METHODS, "methods": METHODS }));
        }
        "system.identify" => {
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::Identify {
                    caller: params.get("caller").cloned(),
                    reply,
                },
                rx,
            )
        }
        "window.activate" => {
            let activation_token = match params.get("activation_token") {
                None | Some(Value::Null) => None,
                Some(Value::String(token)) if !token.contains('\0') => {
                    (!token.is_empty()).then(|| token.clone())
                }
                _ => {
                    return error_response(
                        id,
                        BridgeError::invalid_params(
                            "activation_token must be a string without NUL characters",
                        ),
                    );
                }
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::ActivateWindow {
                    activation_token,
                    reply,
                },
                rx,
            )
        }
        "session.save" => {
            let (reply, rx) = mpsc::channel();
            (ControlCommand::SaveSession { reply }, rx)
        }
        "workspace.current" => {
            let (reply, rx) = mpsc::channel();
            (ControlCommand::CurrentWorkspace { reply }, rx)
        }
        "workspace.list" => {
            let (reply, rx) = mpsc::channel();
            (ControlCommand::ListWorkspaces { reply }, rx)
        }
        "pane.list" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (ControlCommand::ListPanes { target, reply }, rx)
        }
        "pane.surfaces" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::ListPaneSurfaces {
                    target,
                    pane_id: optional_string(params, &["pane_id", "id"]),
                    reply,
                },
                rx,
            )
        }
        "pane.create" => {
            let request = match parse_create_pane_request(params) {
                Ok(request) => request,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (ControlCommand::CreatePane { request, reply }, rx)
        }
        "pane.swap" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let first_pane_id =
                match optional_ref_handle(params, &["first_pane_id", "pane_id"], "pane:") {
                    Ok(Some(handle)) if !handle.trim().is_empty() => handle,
                    Ok(_) => {
                        return error_response(
                            id,
                            BridgeError::invalid_params("pane.swap requires pane_id/first_pane_id"),
                        )
                    }
                    Err(error) => return error_response(id, error),
                };
            let second_pane_id =
                match optional_ref_handle(params, &["second_pane_id", "target_pane_id"], "pane:") {
                    Ok(Some(handle)) if !handle.trim().is_empty() => handle,
                    Ok(_) => {
                        return error_response(
                            id,
                            BridgeError::invalid_params(
                                "pane.swap requires target_pane_id/second_pane_id",
                            ),
                        )
                    }
                    Err(error) => return error_response(id, error),
                };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::SwapPanes {
                    target,
                    first_pane_id,
                    second_pane_id,
                    reply,
                },
                rx,
            )
        }
        "pane.break" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let pane_hint = match optional_ref_handle(params, &["pane_id", "id"], "pane:") {
                Ok(pane_hint) => pane_hint,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_surface_handle(params, &["surface_id"]) {
                Ok(surface_hint) => surface_hint,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::BreakPane {
                    target,
                    pane_hint,
                    surface_hint,
                    reply,
                },
                rx,
            )
        }
        "pane.join" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let target_pane_id = match optional_ref_handle(params, &["target_pane_id"], "pane:") {
                Ok(Some(handle)) if !handle.trim().is_empty() => handle,
                Ok(_) => {
                    return error_response(
                        id,
                        BridgeError::invalid_params("pane.join requires target_pane_id"),
                    )
                }
                Err(error) => return error_response(id, error),
            };
            let source_pane_id =
                match optional_ref_handle(params, &["source_pane_id", "pane_id"], "pane:") {
                    Ok(source_pane_id) => source_pane_id,
                    Err(error) => return error_response(id, error),
                };
            let source_surface_id = match optional_surface_handle(params, &["surface_id"]) {
                Ok(source_surface_id) => source_surface_id,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::JoinPane {
                    target,
                    source_pane_id,
                    source_surface_id,
                    target_pane_id,
                    reply,
                },
                rx,
            )
        }
        "pane.last" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (ControlCommand::LastPane { target, reply }, rx)
        }
        "pane.resize" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let pane_id = match optional_ref_handle(params, &["pane_id", "id"], "pane:") {
                Ok(Some(handle)) if !handle.trim().is_empty() => handle,
                Ok(_) => {
                    return error_response(
                        id,
                        BridgeError::invalid_params("pane.resize requires pane_id"),
                    )
                }
                Err(error) => return error_response(id, error),
            };
            let direction = match parse_direction_param(params, "pane.resize") {
                Ok(direction) => direction,
                Err(error) => return error_response(id, error),
            };
            let amount = match params.get("amount") {
                None | Some(Value::Null) => 1,
                Some(Value::Number(number)) => match number.as_u64().filter(|v| *v > 0) {
                    Some(amount) => amount,
                    None => {
                        return error_response(
                            id,
                            BridgeError::invalid_params(
                                "pane.resize amount must be a positive integer",
                            ),
                        )
                    }
                },
                Some(_) => {
                    return error_response(
                        id,
                        BridgeError::invalid_params(
                            "pane.resize amount must be a positive integer",
                        ),
                    )
                }
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::ResizePane {
                    target,
                    pane_id,
                    direction,
                    amount,
                    reply,
                },
                rx,
            )
        }
        "surface.list" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (ControlCommand::ListSurfaces { target, reply }, rx)
        }
        "surface.health" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_ref_handle(params, &["surface_id", "id"], "surface:")
            {
                Ok(surface_hint) => surface_hint,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::SurfaceHealth {
                    target,
                    surface_hint,
                    reply,
                },
                rx,
            )
        }
        "surface.read_text" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_surface_handle(params, &["surface_id", "id"]) {
                Ok(surface_hint) => surface_hint,
                Err(error) => return error_response(id, error),
            };
            let (scrollback, lines) = match parse_read_text_options(params) {
                Ok(options) => options,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::ReadSurfaceText {
                    target,
                    surface_hint,
                    scrollback,
                    lines,
                    reply,
                },
                rx,
            )
        }
        "surface.clear_history" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_surface_handle(params, &["surface_id", "id"]) {
                Ok(surface_hint) => surface_hint,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::ClearSurfaceHistory {
                    target,
                    surface_hint,
                    reply,
                },
                rx,
            )
        }
        "workspace.create" => {
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::CreateWorkspace {
                    name: optional_string(params, &["name", "title"]),
                    cwd: optional_string(params, &["cwd"]),
                    command: optional_string(params, &["command"]),
                    reply,
                },
                rx,
            )
        }
        "workspace.select" => {
            let target = match parse_required_workspace_target(params, true, method) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (ControlCommand::SelectWorkspace { target, reply }, rx)
        }
        "workspace.next" => {
            let (reply, rx) = mpsc::channel();
            (ControlCommand::RelativeWorkspace { delta: 1, reply }, rx)
        }
        "workspace.previous" => {
            let (reply, rx) = mpsc::channel();
            (ControlCommand::RelativeWorkspace { delta: -1, reply }, rx)
        }
        "workspace.last" => {
            let (reply, rx) = mpsc::channel();
            (ControlCommand::LastWorkspace { reply }, rx)
        }
        "workspace.rename" => {
            let Some(title) = optional_string(params, &["title", "name"]) else {
                return error_response(
                    id,
                    BridgeError::invalid_params("workspace.rename requires title/name"),
                );
            };
            let target = match parse_changed_workspace_target(params, method) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::RenameWorkspace {
                    target,
                    title,
                    reply,
                },
                rx,
            )
        }
        "workspace.set_color" => {
            let color = match parse_workspace_color(params) {
                Ok(color) => color,
                Err(error) => return error_response(id, error),
            };
            let target = match parse_changed_workspace_target(params, method) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::SetWorkspaceColor {
                    target,
                    color,
                    reply,
                },
                rx,
            )
        }
        "workspace.group_list"
        | "workspace.group_create"
        | "workspace.group_rename"
        | "workspace.group_set_color"
        | "workspace.group_set_collapsed"
        | "workspace.group_delete"
        | "workspace.set_group" => {
            let request = match parse_group_request(method, params) {
                Ok(request) => request,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (ControlCommand::WorkspaceGroup { request, reply }, rx)
        }
        "gui_hook.list" | "gui_hook.set" | "gui_hook.clear" => {
            let request = match parse_gui_hook_request(method, params) {
                Ok(request) => request,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (ControlCommand::GuiHook { request, reply }, rx)
        }
        "workspace.close" => {
            let target = match parse_changed_workspace_target(params, method) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (ControlCommand::CloseWorkspace { target, reply }, rx)
        }
        "surface.send_text" => {
            let Some(text) = params
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
            else {
                return error_response(
                    id,
                    BridgeError::invalid_params("surface.send_text requires text"),
                );
            };
            // allow_name = true: lets agent-team peers address each other by
            // workspace name (e.g. `--workspace codex`) instead of UUID.
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_surface_handle(params, &["surface_id"]) {
                Ok(surface_hint) => surface_hint,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::SendText {
                    target,
                    surface_hint,
                    text,
                    reply,
                },
                rx,
            )
        }
        "surface.create" => {
            let target = match parse_lifecycle_workspace_target(params) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (browser, url) = match parse_surface_kind(params) {
                Ok(kind) => kind,
                Err(error) => return error_response(id, error),
            };
            let pane_hint = match optional_explicit_handle(params, &["pane_id"], "pane:") {
                Ok(handle) => handle,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::CreateSurface {
                    target,
                    pane_hint,
                    browser,
                    url,
                    reply,
                },
                rx,
            )
        }
        "surface.close" => {
            let target = match parse_lifecycle_workspace_target(params) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_explicit_handle(params, &["surface_id"], "surface:") {
                Ok(handle) => handle,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::CloseSurface {
                    target,
                    surface_hint,
                    reply,
                },
                rx,
            )
        }
        "surface.focus" => {
            let target = match parse_lifecycle_workspace_target(params) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_explicit_handle(params, &["surface_id"], "surface:") {
                Ok(handle) => handle,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::FocusSurface {
                    target,
                    surface_hint,
                    reply,
                },
                rx,
            )
        }
        "pane.focus" => {
            let target = match parse_lifecycle_workspace_target(params) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let pane_hint = match optional_explicit_handle(params, &["pane_id"], "pane:") {
                Ok(handle) => handle,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::FocusPane {
                    target,
                    pane_hint,
                    reply,
                },
                rx,
            )
        }
        "tab.action" => {
            let Some(action) = optional_string(params, &["action"]) else {
                return error_response(
                    id,
                    BridgeError::invalid_params("tab.action requires action"),
                );
            };
            let target = match parse_lifecycle_workspace_target(params) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_tab_handle(params) {
                Ok(handle) => handle,
                Err(error) => return error_response(id, error),
            };
            let title = match params.get("title") {
                None => None,
                Some(Value::String(title)) if !title.contains('\0') => Some(title.clone()),
                Some(_) => {
                    return error_response(
                        id,
                        BridgeError::invalid_params(
                            "title must be a string without NUL characters",
                        ),
                    )
                }
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::TabAction {
                    target,
                    surface_hint,
                    action,
                    title,
                    reply,
                },
                rx,
            )
        }
        "surface.send_key" => {
            let Some(key) = optional_string(params, &["key"]) else {
                return error_response(
                    id,
                    BridgeError::invalid_params("surface.send_key requires key"),
                );
            };
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_surface_handle(params, &["surface_id"]) {
                Ok(surface_hint) => surface_hint,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::SendKey {
                    target,
                    surface_hint,
                    key,
                    reply,
                },
                rx,
            )
        }
        "browser.open_split" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_surface_handle(params, &["surface_id", "id"]) {
                Ok(surface_hint) => surface_hint,
                Err(error) => return error_response(id, error),
            };
            let url = match optional_browser_url(params) {
                Ok(url) => url,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::BrowserOpenSplit {
                    target,
                    surface_hint,
                    url,
                    reply,
                },
                rx,
            )
        }
        "browser.navigate" | "browser.url.get" | "browser.back" | "browser.forward"
        | "browser.reload" => {
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let surface_hint = match optional_surface_handle(params, &["surface_id", "id"]) {
                Ok(surface_hint) => surface_hint,
                Err(error) => return error_response(id, error),
            };
            let action = match method {
                "browser.navigate" => match optional_browser_url(params) {
                    Ok(Some(url)) => BrowserControlAction::Navigate { url },
                    Ok(None) => {
                        return error_response(
                            id,
                            BridgeError::invalid_params("browser.navigate requires url"),
                        )
                    }
                    Err(error) => return error_response(id, error),
                },
                "browser.url.get" => BrowserControlAction::GetUrl,
                "browser.back" => BrowserControlAction::Back,
                "browser.forward" => BrowserControlAction::Forward,
                "browser.reload" => BrowserControlAction::Reload,
                _ => unreachable!(),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::BrowserAction {
                    target,
                    surface_hint,
                    action,
                    reply,
                },
                rx,
            )
        }
        "notification.create" => {
            // Title is required; subtitle and body are optional. This mirrors
            // cmux notify's shape (title/subtitle/body) and maps onto the
            // existing sidebar unread pipeline.
            let Some(title) = optional_string(params, &["title"]) else {
                return error_response(
                    id,
                    BridgeError::invalid_params("notification.create requires title"),
                );
            };
            let subtitle = optional_string(params, &["subtitle"]).unwrap_or_default();
            let body = optional_string(params, &["body", "message"]).unwrap_or_default();
            // allow_name = true: lets agent hooks target a peer by name.
            let target = match parse_optional_workspace_target(params, true) {
                Ok(target) => target,
                Err(error) => return error_response(id, error),
            };
            let (reply, rx) = mpsc::channel();
            (
                ControlCommand::CreateNotification {
                    target,
                    surface_hint: optional_string(params, &["surface_id", "tab_id"]),
                    title,
                    subtitle,
                    body,
                    reply,
                },
                rx,
            )
        }
        _ => {
            return error_response(
                id,
                BridgeError::new(UNKNOWN_METHOD_CODE, format!("unknown method: {method}")),
            );
        }
    };

    let (command, reply_rx) = queued;

    let delivery = Arc::new(Delivery::default());
    dispatch(command, &delivery);
    await_reply(id, &reply_rx, &delivery, REPLY_DEADLINE)
}

fn error_response(id: Option<Value>, error: BridgeError) -> V2Response {
    V2Response::error(id, error.code, error.message, error.data)
}

fn dispatch_request(input: &str, dispatch: &Dispatch<'_>) -> V2Response {
    match parse_request(input) {
        Ok(request) => handle_method(request.id, &request.method, request.params, dispatch),
        Err(error) => error_response(None, error),
    }
}

fn handle_client(stream: UnixStream, dispatch: &Dispatch<'_>) -> io::Result<()> {
    stream.set_read_timeout(Some(request_io::CLIENT_IDLE_TIMEOUT))?;
    let reader_stream = stream.try_clone()?;
    reader_stream.set_read_timeout(Some(request_io::CLIENT_IDLE_TIMEOUT))?;
    let mut reader = io::BufReader::new(reader_stream);
    let mut writer = stream;
    let mut line_buf = Vec::with_capacity(4096);

    loop {
        if !read_request_frame(&mut reader, &mut line_buf)? {
            return Ok(());
        }

        let response = match std::str::from_utf8(&line_buf) {
            Ok(input) => {
                let input = input.trim_end_matches(['\n', '\r']);
                if input.is_empty() {
                    continue;
                }
                dispatch_request(input, dispatch)
            }
            Err(error) => error_response(
                None,
                BridgeError::new(
                    PARSE_ERROR_CODE,
                    format!("invalid request payload: {error}"),
                ),
            ),
        };
        let mut payload = serde_json::to_string(&response)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        payload.push('\n');
        writer.write_all(payload.as_bytes())?;
        writer.flush()?;
    }
}

struct ConnectionSlot {
    active_connections: Arc<AtomicUsize>,
}

impl ConnectionSlot {
    fn try_acquire(active_connections: Arc<AtomicUsize>) -> Option<Self> {
        active_connections
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < request_io::MAX_CONNECTIONS).then_some(current + 1)
            })
            .ok()?;
        Some(Self { active_connections })
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.active_connections.fetch_sub(1, Ordering::AcqRel);
    }
}

fn command_needs_browser_sandbox(command: &ControlCommand) -> bool {
    matches!(
        command,
        ControlCommand::CreateSurface { browser: true, .. }
            | ControlCommand::CreatePane {
                request: CreatePaneRequest {
                    pane_type: PaneCreateType::Browser,
                    ..
                },
                ..
            }
            | ControlCommand::BrowserOpenSplit { .. }
            | ControlCommand::BrowserAction { .. }
    )
}

type CommandDispatcher = Arc<dyn Fn(ControlCommand, &Arc<Delivery>) + Send + Sync>;

/// Running control socket server owned by the GTK host window.
///
/// Stopping or dropping the handle wakes the accept loop, closes the listener,
/// and unlinks the bound socket file if it still matches our inode.
pub struct ControlServerHandle {
    socket_path: PathBuf,
    #[cfg(test)]
    is_fallback: bool,
    shutdown: Arc<AtomicBool>,
    wakeup_tx: Option<UnixStream>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ControlServerHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    #[cfg(test)]
    pub fn is_fallback(&self) -> bool {
        self.is_fallback
    }

    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(mut tx) = self.wakeup_tx.take() {
            let _ = tx.write_all(&[1]);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ControlServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start the control socket server in a background thread and dispatch each
/// command onto the GTK main context.
pub fn start(dispatch: fn(ControlCommand)) -> Result<ControlServerHandle, String> {
    let context = glib::MainContext::default();
    let dispatch = Arc::new(move |command: ControlCommand, delivery: &Arc<Delivery>| {
        let needs_browser_sandbox = command_needs_browser_sandbox(&command);
        if needs_browser_sandbox {
            let _ = crate::browser_sandbox::wait_for_availability_blocking();
        }
        let delivery = delivery.clone();
        context.invoke(move || {
            if !delivery.start() {
                return;
            }
            if needs_browser_sandbox {
                crate::browser_sandbox::flush_ready_waiters();
            }
            dispatch(command);
        });
    });

    let primary_path = resolve_socket_path(None, SocketMode::Runtime);
    let control_mode = SocketControlMode::from_env_for_server();
    let allow_fallback = !has_explicit_socket_env()
        || std::env::var_os("LIMUX_SURFACE_ID").is_some_and(|value| !value.is_empty());
    let policy =
        SocketBindPolicy::runtime(control_mode.requires_owner_only_socket(), allow_fallback);
    start_with_policy(&primary_path, policy, control_mode, dispatch)
}

/// Keeps the bound listener open until after `remove_owned_socket` runs on drop,
/// preventing inode recycling and TOCTOU races with restarting instances.
struct OwnedControlListener {
    bound: BoundSocketListener,
}

impl Drop for OwnedControlListener {
    fn drop(&mut self) {
        if let Err(error) = remove_owned_socket(&self.bound.path, self.bound.identity) {
            eprintln!(
                "limux: failed to remove control socket ({}): {error}",
                self.bound.path.display()
            );
        }
    }
}

fn start_with_policy(
    primary_path: &Path,
    policy: SocketBindPolicy,
    control_mode: SocketControlMode,
    dispatch: CommandDispatcher,
) -> Result<ControlServerHandle, String> {
    let owned = OwnedControlListener {
        bound: bind_listener_with_policy(primary_path, policy).map_err(|error| {
            let detail = format!(
                "control socket bind failed ({}): {error}",
                primary_path.display()
            );
            eprintln!("limux: {detail}");
            detail
        })?,
    };

    if let Err(error) = owned.bound.listener.set_nonblocking(true) {
        let detail = format!(
            "failed to configure control socket ({}): {error}",
            owned.bound.path.display()
        );
        eprintln!("limux: {detail}");
        return Err(detail);
    }

    let (wakeup_rx, wakeup_tx) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(error) => {
            let detail = format!("failed to create control socket wakeup pipe: {error}");
            eprintln!("limux: {detail}");
            return Err(detail);
        }
    };
    if let Err(error) = wakeup_rx.set_nonblocking(true) {
        let detail = format!("failed to configure control socket wakeup pipe: {error}");
        eprintln!("limux: {detail}");
        return Err(detail);
    }

    let socket_path = owned.bound.path.clone();
    let is_fallback = owned.bound.is_fallback;
    if is_fallback {
        eprintln!(
            "limux: primary control socket ({}) is in use; using instance socket at {}",
            primary_path.display(),
            socket_path.display()
        );
    } else {
        eprintln!("limux: control socket at {}", socket_path.display());
    }

    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = Arc::clone(&shutdown);

    let thread = std::thread::Builder::new()
        .name("limux-control".into())
        .spawn(move || {
            run_accept_loop(owned, wakeup_rx, thread_shutdown, control_mode, dispatch);
        })
        .map_err(|error| {
            let detail = format!("failed to spawn control server thread: {error}");
            eprintln!("limux: {detail}");
            detail
        })?;

    Ok(ControlServerHandle {
        socket_path,
        #[cfg(test)]
        is_fallback,
        shutdown,
        wakeup_tx: Some(wakeup_tx),
        thread: Some(thread),
    })
}

fn run_accept_loop(
    owned: OwnedControlListener,
    wakeup_rx: UnixStream,
    shutdown: Arc<AtomicBool>,
    control_mode: SocketControlMode,
    dispatch: CommandDispatcher,
) {
    let active_connections = Arc::new(AtomicUsize::new(0));
    let mut fds = [
        libc::pollfd {
            fd: owned.bound.listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wakeup_rx.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    while !shutdown.load(Ordering::Acquire) {
        fds[0].revents = 0;
        fds[1].revents = 0;
        // SAFETY: `fds` points to a valid array of 2 `pollfd` structs for the duration of `poll`.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            eprintln!("limux: control poll error: {error}");
            break;
        }
        if shutdown.load(Ordering::Acquire)
            || (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                != 0
        {
            break;
        }
        if (fds[0].revents & libc::POLLNVAL) != 0 {
            eprintln!("limux: control listener fd became invalid; stopping control server");
            break;
        }
        if (fds[0].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0 {
            let mut fatal_listener_error = false;
            let mut transient_accept_error = false;
            loop {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                match owned.bound.listener.accept() {
                    Ok((stream, _)) => {
                        if let Err(error) = stream.set_nonblocking(false) {
                            eprintln!("limux: failed to configure control client socket: {error}");
                            continue;
                        }
                        let Some(slot) = ConnectionSlot::try_acquire(active_connections.clone())
                        else {
                            eprintln!(
                                "limux: rejecting control client, too many active connections"
                            );
                            continue;
                        };
                        let peer = match auth::authorize_peer(&stream, control_mode) {
                            Ok(peer) => peer,
                            Err(error) => {
                                eprintln!("limux: rejected control client: {error}");
                                continue;
                            }
                        };
                        let dispatch = dispatch.clone();
                        std::thread::Builder::new()
                            .name("limux-ctrl-conn".into())
                            .spawn(move || {
                                let _slot = slot;
                                if let Err(error) = handle_client(stream, dispatch.as_ref()) {
                                    if !matches!(
                                        error.kind(),
                                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                                    ) {
                                        eprintln!(
                                            "limux: control connection error for pid={} uid={}: {error}",
                                            peer.pid, peer.uid
                                        );
                                    }
                                }
                            })
                            .ok();
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        eprintln!("limux: control accept error: {error}");
                        if matches!(
                            error.raw_os_error(),
                            Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP)
                        ) {
                            fatal_listener_error = true;
                        } else {
                            transient_accept_error = true;
                        }
                        break;
                    }
                }
            }
            if fatal_listener_error {
                break;
            }
            if (transient_accept_error || (fds[0].revents & (libc::POLLERR | libc::POLLHUP)) != 0)
                && !shutdown.load(Ordering::Acquire)
            {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    drop(owned);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    fn dispatch_request(input: &str, dispatch: &dyn Fn(ControlCommand)) -> V2Response {
        super::dispatch_request(input, &|command, _| dispatch(command))
    }

    fn handle_client(stream: UnixStream, dispatch: &dyn Fn(ControlCommand)) -> io::Result<()> {
        super::handle_client(stream, &|command, _| dispatch(command))
    }

    fn timed_out_message(delivery: &Delivery) -> String {
        let (_reply, reply_rx) = mpsc::channel();
        let response = await_reply(None, &reply_rx, delivery, Duration::from_millis(1));
        let error = response.error.expect("no reply was sent");
        assert_eq!(error.code, INTERNAL_ERROR_CODE);
        error.message
    }

    #[test]
    fn a_command_whose_caller_timed_out_does_not_start_later() {
        let delivery = Delivery::default();
        assert_eq!(timed_out_message(&delivery), "control command timed out");
        assert!(!delivery.start());
    }

    #[test]
    fn a_command_that_started_before_the_deadline_is_not_reported_as_cancelled() {
        let delivery = Delivery::default();
        assert!(delivery.start());
        assert_eq!(
            timed_out_message(&delivery),
            "control command timed out; it may still complete"
        );
    }

    #[test]
    fn parses_v2_request_directly() {
        let request = parse_request(r#"{"id":"1","method":"system.ping","params":{}}"#)
            .expect("v2 request should parse");
        assert_eq!(request.id, Some(Value::String("1".to_string())));
        assert_eq!(request.method, "system.ping");
    }

    #[test]
    fn parses_v1_request_envelope() {
        let request = parse_request(r#"{"command":"workspace.create","args":{"cwd":"/tmp"}}"#)
            .expect("v1 request should parse");
        assert_eq!(request.method, "workspace.create");
        assert_eq!(request.params["cwd"], "/tmp");
    }

    #[test]
    fn window_activate_queues_presentation_with_an_optional_opaque_token() {
        for (params, expected) in [
            (json!({}), None),
            (json!({ "activation_token": null }), None),
            (json!({ "activation_token": "" }), None),
            (
                json!({ "activation_token": " opaque token " }),
                Some(" opaque token "),
            ),
        ] {
            let response = dispatch_request(
                &json!({ "id": "activate", "method": "window.activate", "params": params })
                    .to_string(),
                &|command| match command {
                    ControlCommand::ActivateWindow {
                        activation_token,
                        reply,
                    } => {
                        assert_eq!(activation_token.as_deref(), expected);
                        reply.send(Ok(json!({ "presented": true }))).unwrap();
                    }
                    other => panic!("unexpected command: {other:?}"),
                },
            );
            assert_eq!(response.error, None);
            assert_eq!(response.id, Some(json!("activate")));
            assert_eq!(response.result, Some(json!({ "presented": true })));
        }
    }

    #[test]
    fn window_activate_rejects_invalid_tokens_before_gtk_dispatch() {
        for token in [json!(42), json!(true), json!({}), json!("token\0suffix")] {
            let response = dispatch_request(
                &json!({ "method": "window.activate", "params": { "activation_token": token } })
                    .to_string(),
                &|command| panic!("invalid activation token should not dispatch: {command:?}"),
            );
            assert_eq!(
                response.error.as_ref().map(|error| error.code),
                Some(INVALID_PARAMS_CODE)
            );
        }
    }

    #[test]
    fn session_save_dispatches_to_gtk_host() {
        let response = dispatch_request(
            &json!({ "id": "save", "method": "session.save", "params": {} }).to_string(),
            &|command| match command {
                ControlCommand::SaveSession { reply } => {
                    reply
                        .send(Ok(json!({
                            "saved": true,
                            "path": "/tmp/session.json",
                            "workspaces": 2,
                            "tabs": 5,
                            "restorable_agents": 3
                        })))
                        .unwrap();
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );
        assert_eq!(response.error, None);
        assert_eq!(response.id, Some(json!("save")));
        assert_eq!(
            response.result,
            Some(json!({
                "saved": true,
                "path": "/tmp/session.json",
                "workspaces": 2,
                "tabs": 5,
                "restorable_agents": 3
            }))
        );
    }

    #[test]
    fn send_text_preserves_whitespace_for_every_alias() {
        for method in ["surface.send_text", "send-text", "send"] {
            for text in ["  alpha\nbeta\t \n", "\n\t  ", "  λ 🦀 \n"] {
                let response = dispatch_request(
                    &json!({ "id": 1, "method": method, "params": { "text": text } }).to_string(),
                    &|command| match command {
                        ControlCommand::SendText {
                            text: actual,
                            reply,
                            ..
                        } => {
                            assert_eq!(actual, text);
                            reply.send(Ok(json!({}))).unwrap();
                        }
                        other => panic!("unexpected command: {other:?}"),
                    },
                );
                assert_eq!(response.error, None);
            }
        }
    }

    #[test]
    fn send_text_rejects_missing_empty_and_non_string_text() {
        for params in [json!({}), json!({ "text": "" }), json!({ "text": 1 })] {
            let response = dispatch_request(
                &json!({ "method": "surface.send_text", "params": params }).to_string(),
                &|command| panic!("invalid text should not dispatch: {command:?}"),
            );
            assert_eq!(
                response.error.as_ref().map(|error| error.code),
                Some(INVALID_PARAMS_CODE)
            );
        }
    }

    #[test]
    fn invalid_utf8_returns_parse_error_and_keeps_connection_open() {
        let (client, server) = UnixStream::pair().expect("socket pair should open");
        let server_task = std::thread::spawn(move || {
            handle_client(server, &|command| {
                panic!("ping should not dispatch a GTK command: {command:?}")
            })
        });

        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("read timeout should set");
        let reader_stream = client.try_clone().expect("client should clone");
        let mut reader = io::BufReader::new(reader_stream);
        let mut writer = client;

        writer
            .write_all(b"\xff\n{\"id\":\"after-error\",\"method\":\"system.ping\",\"params\":{}}\n")
            .expect("requests should write");
        writer.flush().expect("requests should flush");

        let mut response_line = String::new();
        reader
            .read_line(&mut response_line)
            .expect("parse error should read");
        let response: Value =
            serde_json::from_str(response_line.trim()).expect("response should be valid json");
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"]["code"], PARSE_ERROR_CODE);

        response_line.clear();
        reader
            .read_line(&mut response_line)
            .expect("ping response should read");
        let response: Value =
            serde_json::from_str(response_line.trim()).expect("response should be valid json");
        assert_eq!(response["id"], "after-error");
        assert_eq!(response["result"]["pong"], true);

        drop(reader);
        drop(writer);
        server_task
            .join()
            .expect("server thread should join")
            .expect("server should stop at EOF");
    }

    #[test]
    fn workspace_target_prefers_handle_over_index() {
        let params = json!({
            "workspace_id": "workspace:abc",
            "index": 2
        });
        let target =
            parse_optional_workspace_target(params.as_object().expect("object params"), true)
                .expect("target should parse");
        assert_eq!(target, WorkspaceTarget::Handle("workspace:abc".to_string()));
    }

    #[test]
    fn workspace_target_treats_cli_workspace_id_as_name_when_allowed() {
        let params = json!({
            "workspace_id": "claude"
        });
        let target =
            parse_optional_workspace_target(params.as_object().expect("object params"), true)
                .expect("target should parse");
        assert_eq!(target, WorkspaceTarget::Name("claude".to_string()));
    }

    #[test]
    fn workspace_target_treats_digits_in_a_string_as_a_name() {
        for (value, expected) in [
            (json!("2024"), WorkspaceTarget::Name("2024".to_string())),
            (json!(2024), WorkspaceTarget::Handle("2024".to_string())),
        ] {
            let params = json!({ "workspace_id": value });
            let target =
                parse_optional_workspace_target(params.as_object().expect("object params"), true)
                    .expect("target should parse");
            assert_eq!(target, expected);
        }
    }

    #[test]
    fn workspace_target_preserves_raw_uuid_workspace_ids_when_names_are_allowed() {
        let workspace_id = "2b8b5ca4-0200-4433-9f7c-d5c9f725be50";
        let params = json!({
            "workspace_id": workspace_id
        });
        let target =
            parse_optional_workspace_target(params.as_object().expect("object params"), true)
                .expect("target should parse");
        assert_eq!(target, WorkspaceTarget::Handle(workspace_id.to_string()));
    }

    #[test]
    fn lifecycle_targets_preserve_numeric_and_prefixed_handles() {
        for (method, field) in [
            ("surface.create", "pane_id"),
            ("new-surface", "pane_id"),
            ("pane.focus", "pane_id"),
            ("focus-pane", "pane_id"),
            ("surface.close", "surface_id"),
            ("close-surface", "surface_id"),
            ("surface.focus", "surface_id"),
            ("focus-surface", "surface_id"),
            ("tab.action", "tab_id"),
            ("tab-action", "surface_id"),
        ] {
            for handle in [
                json!(12),
                json!(if field == "pane_id" {
                    "pane:12"
                } else {
                    "surface:12"
                }),
            ] {
                let mut params = json!({"workspace_id": 7, "action": "focus"});
                params[field] = handle;
                let response = dispatch_request(
                    &json!({"method": method, "params": params}).to_string(),
                    &|command| {
                        let (target, handle, reply) = match command {
                            ControlCommand::CreateSurface {
                                target,
                                pane_hint,
                                reply,
                                ..
                            }
                            | ControlCommand::FocusPane {
                                target,
                                pane_hint,
                                reply,
                            } => (target, pane_hint, reply),
                            ControlCommand::CloseSurface {
                                target,
                                surface_hint,
                                reply,
                            }
                            | ControlCommand::FocusSurface {
                                target,
                                surface_hint,
                                reply,
                            }
                            | ControlCommand::TabAction {
                                target,
                                surface_hint,
                                reply,
                                ..
                            } => (target, surface_hint, reply),
                            other => panic!("unexpected command: {other:?}"),
                        };
                        assert_eq!(target, WorkspaceTarget::Handle("7".to_string()));
                        assert_eq!(handle.as_deref(), Some("12"));
                        reply.send(Ok(json!({}))).unwrap();
                    },
                );
                assert_eq!(response.error, None, "{method}");
            }
        }
    }

    #[test]
    fn lifecycle_rejects_malformed_explicit_targets_before_dispatch() {
        for (method, field) in [
            ("surface.create", "pane_id"),
            ("pane.focus", "pane_id"),
            ("surface.close", "surface_id"),
            ("surface.focus", "surface_id"),
            ("tab.action", "surface_id"),
            ("tab.action", "tab_id"),
        ] {
            for key in [field, "workspace_id", "name"] {
                for invalid in [
                    Value::Null,
                    json!(""),
                    json!(" "),
                    json!([]),
                    json!({}),
                    json!(false),
                    json!(-1),
                    json!(1.5),
                ] {
                    let mut params = json!({"action": "close"});
                    params[key] = invalid;
                    let response = dispatch_request(
                        &json!({"method": method, "params": params}).to_string(),
                        &|command| panic!("invalid target reached GTK: {command:?}"),
                    );
                    assert_eq!(
                        response.error.map(|error| error.code),
                        Some(INVALID_PARAMS_CODE),
                        "{method}: {params}"
                    );
                }
            }
        }
        for params in [
            json!({"surface_id": "surface:", "tab_id": "valid"}),
            json!({"surface_id": "valid", "tab_id": []}),
            json!({"surface_id": "valid", "tab_id": "tab:"}),
        ] {
            let mut params = params;
            params["action"] = json!("close");
            let response = dispatch_request(
                &json!({"method": "tab.action", "params": params}).to_string(),
                &|command| panic!("invalid alias reached GTK: {command:?}"),
            );
            assert_eq!(
                response.error.map(|error| error.code),
                Some(INVALID_PARAMS_CODE)
            );
        }
    }

    #[test]
    fn tab_action_preserves_tab_refs_and_empty_titles_but_rejects_nul() {
        for title in [
            json!(""),
            json!("custom"),
            json!("bad\u{0}title"),
            json!([]),
            Value::Null,
        ] {
            let valid = title.as_str().is_some_and(|title| !title.contains('\0'));
            let response = dispatch_request(
                &json!({"method": "tab.action", "params": {"action": "rename", "tab_id": "tab:tab-uuid", "title": title}}).to_string(),
                &|command| {
                    assert!(valid, "invalid title reached GTK");
                    match command {
                        ControlCommand::TabAction { surface_hint, title: actual, reply, .. } => {
                            assert_eq!(surface_hint.as_deref(), Some("tab-uuid"));
                            assert_eq!(actual.as_deref(), title.as_str());
                            reply.send(Ok(json!({}))).unwrap();
                        }
                        other => panic!("unexpected command: {other:?}"),
                    }
                },
            );
            assert_eq!(
                response.error.map(|error| error.code),
                (!valid).then_some(INVALID_PARAMS_CODE)
            );
        }
    }

    #[test]
    fn surface_create_validates_kind_and_url_before_dispatch() {
        for params in [
            json!({"type": "unknown"}),
            json!({"kind": []}),
            json!({"type": null}),
            json!({"type": "terminal", "kind": "browser"}),
            json!({"url": []}),
            json!({"url": ""}),
            json!({"url": "not a URL"}),
            json!({"url": "https://"}),
            json!({"url": "https://example.com/\u{0}"}),
            json!({"url": "https://example.com/a\nb"}),
            json!({"type": "terminal", "url": "about:blank"}),
        ] {
            let response = dispatch_request(
                &json!({"method": "surface.create", "params": params}).to_string(),
                &|command| panic!("invalid surface creation reached GTK: {command:?}"),
            );
            assert_eq!(
                response.error.map(|error| error.code),
                Some(INVALID_PARAMS_CODE),
                "{params}"
            );
        }
        for (params, expected_browser, expected_url) in [
            (json!({}), false, None),
            (json!({"type": "browser"}), true, None),
            (json!({"url": "about:blank"}), true, Some("about:blank")),
            (
                json!({"kind": "browser", "url": "https://example.com/"}),
                true,
                Some("https://example.com/"),
            ),
        ] {
            let response = dispatch_request(
                &json!({"method": "surface.create", "params": params}).to_string(),
                &|command| match command {
                    ControlCommand::CreateSurface {
                        browser,
                        url,
                        reply,
                        ..
                    } => {
                        assert_eq!(browser, expected_browser);
                        assert_eq!(url.as_deref(), expected_url);
                        reply.send(Ok(json!({}))).unwrap();
                    }
                    other => panic!("unexpected command: {other:?}"),
                },
            );
            assert_eq!(response.error, None);
        }
    }

    #[test]
    fn workspace_set_color_parses_names_and_clears() {
        for (color, expected) in [
            (json!("blue"), Some(WorkspaceColor::Blue)),
            (json!(" Pink "), Some(WorkspaceColor::Pink)),
            (json!("none"), None),
            (Value::Null, None),
        ] {
            let response = dispatch_request(
                &json!({"method": "workspace.set_color", "params": {"color": color}}).to_string(),
                &|command| match command {
                    ControlCommand::SetWorkspaceColor {
                        target,
                        color,
                        reply,
                    } => {
                        assert_eq!(target, WorkspaceTarget::Active);
                        assert_eq!(color, expected);
                        reply.send(Ok(json!({}))).unwrap();
                    }
                    other => panic!("unexpected command: {other:?}"),
                },
            );
            assert_eq!(response.error, None);
        }
    }

    #[test]
    fn workspace_set_color_rejects_missing_and_unknown_colors() {
        for params in [
            json!({}),
            json!({"color": "chartreuse"}),
            json!({"color": 3}),
        ] {
            let response = dispatch_request(
                &json!({"method": "workspace.set_color", "params": params}).to_string(),
                &|command| panic!("unexpected command: {command:?}"),
            );
            let error = response.error.expect("invalid color is rejected");
            assert_eq!(error.code, INVALID_PARAMS_CODE);
        }
    }

    fn dispatched_group_request(method: &str, params: Value) -> GroupRequest {
        let seen = std::cell::RefCell::new(None);
        let response = dispatch_request(
            &json!({"method": method, "params": params}).to_string(),
            &|command| match command {
                ControlCommand::WorkspaceGroup { request, reply } => {
                    *seen.borrow_mut() = Some(request);
                    reply.send(Ok(json!({}))).unwrap();
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );
        assert_eq!(response.error, None, "{method} {params:?}");
        seen.into_inner().expect("group request dispatched")
    }

    fn group_request_error(method: &str, params: Value) -> i64 {
        dispatch_request(
            &json!({"method": method, "params": params}).to_string(),
            &|command| panic!("unexpected command: {command:?}"),
        )
        .error
        .expect("request is rejected")
        .code
    }

    #[test]
    fn group_methods_are_advertised() {
        for method in [
            "workspace.set_group",
            "workspace.group_list",
            "workspace.group_create",
            "workspace.group_rename",
            "workspace.group_set_color",
            "workspace.group_set_collapsed",
            "workspace.group_delete",
        ] {
            assert!(METHODS.contains(&method), "{method}");
        }
    }

    #[test]
    fn group_create_parses_name_color_and_members() {
        assert_eq!(
            dispatched_group_request("workspace.group_create", json!({})),
            GroupRequest::Create {
                name: None,
                color: None,
                workspaces: Vec::new(),
            }
        );
        assert_eq!(
            dispatched_group_request(
                "workspace.group_create",
                json!({
                    "name": " Backend ",
                    "color": "Teal",
                    "workspace_id": "workspace:1",
                    "workspace_ids": ["2", 3],
                })
            ),
            GroupRequest::Create {
                name: Some("Backend".to_string()),
                color: Some(WorkspaceColor::Teal),
                workspaces: vec![
                    WorkspaceTarget::Handle("workspace:1".to_string()),
                    WorkspaceTarget::Handle("2".to_string()),
                    WorkspaceTarget::Handle("3".to_string()),
                ],
            }
        );
        for params in [
            json!({"name": ""}),
            json!({"color": "none"}),
            json!({"color": "chartreuse"}),
            json!({"workspace_ids": "1"}),
            json!({"workspace_ids": [true]}),
        ] {
            assert_eq!(
                group_request_error("workspace.group_create", params),
                INVALID_PARAMS_CODE
            );
        }
    }

    #[test]
    fn group_edits_take_ids_refs_or_names() {
        assert_eq!(
            dispatched_group_request(
                "workspace.group_rename",
                json!({"group_id": "group:abc", "name": "Ops"})
            ),
            GroupRequest::Rename {
                group: "abc".to_string(),
                name: "Ops".to_string(),
            }
        );
        assert_eq!(
            dispatched_group_request(
                "workspace.group_set_color",
                json!({"group": "Backend", "color": "red"})
            ),
            GroupRequest::SetColor {
                group: "Backend".to_string(),
                color: WorkspaceColor::Red,
            }
        );
        assert_eq!(
            dispatched_group_request(
                "workspace.group_set_collapsed",
                json!({"group_id": "abc", "collapsed": true})
            ),
            GroupRequest::SetCollapsed {
                group: "abc".to_string(),
                collapsed: true,
            }
        );
        assert_eq!(
            dispatched_group_request("delete-group", json!({"group_id": "abc"})),
            GroupRequest::Delete {
                group: "abc".to_string(),
            }
        );
        for (method, params) in [
            ("workspace.group_rename", json!({"name": "Ops"})),
            ("workspace.group_rename", json!({"group_id": "abc"})),
            (
                "workspace.group_set_color",
                json!({"group_id": "abc", "color": null}),
            ),
            ("workspace.group_set_collapsed", json!({"group_id": "abc"})),
            ("workspace.group_delete", json!({})),
        ] {
            assert_eq!(group_request_error(method, params), INVALID_PARAMS_CODE);
        }
    }

    #[test]
    fn set_group_requires_an_explicit_group_or_null() {
        assert_eq!(
            dispatched_group_request("workspace.set_group", json!({"group_id": "group:abc"})),
            GroupRequest::SetWorkspaceGroup {
                target: WorkspaceTarget::Active,
                group: Some("abc".to_string()),
            }
        );
        // Like the other group methods, `group` takes an id, ref or name.
        assert_eq!(
            dispatched_group_request("workspace.set_group", json!({"group": "Backend"})),
            GroupRequest::SetWorkspaceGroup {
                target: WorkspaceTarget::Active,
                group: Some("Backend".to_string()),
            }
        );
        assert_eq!(
            dispatched_group_request("workspace.set_group", json!({"group": null})),
            GroupRequest::SetWorkspaceGroup {
                target: WorkspaceTarget::Active,
                group: None,
            }
        );
        assert_eq!(
            dispatched_group_request(
                "workspace.set_group",
                json!({"group_id": null, "workspace_id": "workspace:2"})
            ),
            GroupRequest::SetWorkspaceGroup {
                target: WorkspaceTarget::Handle("workspace:2".to_string()),
                group: None,
            }
        );
        assert_eq!(
            group_request_error("workspace.set_group", json!({})),
            INVALID_PARAMS_CODE
        );
    }

    #[test]
    fn tab_action_requires_an_action() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tab.action",
            "params": { "surface_id": "3:terminal-0" },
        })
        .to_string();

        let response = dispatch_request(&request, &|_command| {
            panic!("tab.action must be rejected before it reaches the GTK loop");
        });

        let error = response
            .error
            .expect("tab.action without --action must error");
        assert_eq!(error.code, INVALID_PARAMS_CODE);
    }

    #[test]
    fn workspace_select_requires_explicit_target() {
        let params = Map::new();
        let error = parse_required_workspace_target(&params, true, "workspace.select")
            .expect_err("workspace.select should require a target");
        assert_eq!(error.code, INVALID_PARAMS_CODE);
    }

    #[test]
    fn pane_create_contract_accepts_raw_and_ref_targets() {
        let params = json!({
            "workspace_id": 7,
            "surface_id": "surface:11",
            "pane_id": "pane:12",
            "direction": "left",
            "type": "terminal",
            "command": "claude"
        });
        let request = parse_create_pane_request(params.as_object().expect("object params"))
            .expect("pane.create request should parse");

        assert_eq!(request.target, WorkspaceTarget::Handle("7".to_string()));
        assert_eq!(request.source_surface_id, Some("11".to_string()));
        assert_eq!(request.source_pane_id, Some("12".to_string()));
        assert_eq!(request.direction, PaneCreateDirection::Left);
        assert_eq!(request.pane_type, PaneCreateType::Terminal);
        assert_eq!(request.command, Some("claude".to_string()));
    }

    #[test]
    fn pane_create_contract_rejects_invalid_direction_and_type() {
        let bad_direction = json!({ "direction": "diagonal" });
        let error = parse_create_pane_request(bad_direction.as_object().expect("object params"))
            .expect_err("invalid direction should fail");
        assert_eq!(error.code, INVALID_PARAMS_CODE);

        let bad_type = json!({ "type": "webview" });
        let error = parse_create_pane_request(bad_type.as_object().expect("object params"))
            .expect_err("invalid type should fail");
        assert_eq!(error.code, INVALID_PARAMS_CODE);
    }

    #[test]
    fn pane_create_contract_validates_browser_and_terminal_fields() {
        let browser = json!({ "type": "browser", "url": "https://example.com" });
        let request = parse_create_pane_request(browser.as_object().expect("object params"))
            .expect("browser pane with valid url should parse");
        assert_eq!(request.pane_type, PaneCreateType::Browser);
        assert_eq!(request.url.as_deref(), Some("https://example.com"));

        let browser_default = json!({ "type": "browser" });
        let request =
            parse_create_pane_request(browser_default.as_object().expect("object params"))
                .expect("browser pane without url should parse");
        assert_eq!(request.pane_type, PaneCreateType::Browser);
        assert_eq!(request.url, None);

        let url_on_terminal = json!({ "url": "https://example.com" });
        let error = parse_create_pane_request(url_on_terminal.as_object().expect("object params"))
            .expect_err("url is browser-only");
        assert_eq!(error.code, INVALID_PARAMS_CODE);

        let cmd_on_browser = json!({ "type": "browser", "command": "echo hi" });
        let error = parse_create_pane_request(cmd_on_browser.as_object().expect("object params"))
            .expect_err("command is terminal-only");
        assert_eq!(error.code, INVALID_PARAMS_CODE);

        let bad_url = json!({ "type": "browser", "url": "not a url" });
        let error = parse_create_pane_request(bad_url.as_object().expect("object params"))
            .expect_err("invalid browser url should fail");
        assert_eq!(error.code, INVALID_PARAMS_CODE);
    }

    #[test]
    fn pane_create_route_queues_create_pane_command() {
        let response = dispatch_request(
            r#"{"id":1,"method":"pane.create","params":{"name":"claude","surface_id":"surface:4:tab","direction":"down","command":"codex"}}"#,
            &|command| match command {
                ControlCommand::CreatePane { request, reply } => {
                    assert_eq!(request.target, WorkspaceTarget::Name("claude".to_string()));
                    assert_eq!(request.source_surface_id, Some("4:tab".to_string()));
                    assert_eq!(request.direction, PaneCreateDirection::Down);
                    assert_eq!(request.command, Some("codex".to_string()));
                    let _ = reply.send(Ok(json!({
                        "pane_id": "9",
                        "pane_ref": "pane:9",
                        "surface_id": "9:tab",
                        "surface_ref": "surface:9:tab"
                    })));
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );

        assert_eq!(response.error, None);
        let result = response.result.expect("pane.create should return a result");
        assert_eq!(result["pane_ref"], "pane:9");
        assert_eq!(result["surface_ref"], "surface:9:tab");
    }

    #[test]
    fn pane_create_route_rejects_invalid_params_before_dispatch() {
        let response = dispatch_request(
            r#"{"id":1,"method":"new-pane","params":{"direction":"diagonal"}}"#,
            &|command| panic!("invalid pane.create should not dispatch: {command:?}"),
        );

        assert_eq!(response.result, None);
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some(INVALID_PARAMS_CODE)
        );
    }

    #[test]
    fn surface_health_route_accepts_surface_refs() {
        let response = dispatch_request(
            r#"{"id":1,"method":"surface.health","params":{"workspace_id":"codex","surface_id":"surface:4:tab"}}"#,
            &|command| match command {
                ControlCommand::SurfaceHealth {
                    target,
                    surface_hint,
                    reply,
                } => {
                    assert_eq!(target, WorkspaceTarget::Name("codex".to_string()));
                    assert_eq!(surface_hint, Some("4:tab".to_string()));
                    let _ = reply.send(Ok(json!({ "surfaces": [] })));
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );

        assert_eq!(response.error, None);
        assert!(response.result.is_some());
    }

    #[test]
    fn terminal_routes_reject_empty_explicit_targets_before_dispatch() {
        for method in [
            "surface.send_text",
            "send-text",
            "send",
            "surface.send_key",
            "send-key",
            "surface.read_text",
            "read-screen",
            "capture-pane",
        ] {
            for target in ["", "   ", "surface:", " surface:   "] {
                let request = json!({ "id": 1, "method": method, "params": { "surface_id": target, "text": "must not be sent", "key": "Enter" } });
                let response = dispatch_request(&request.to_string(), &|command| {
                    panic!("invalid target dispatched: {command:?}")
                });
                assert_eq!(
                    response.error.as_ref().map(|error| error.code),
                    Some(INVALID_PARAMS_CODE),
                    "{method} target {target:?}"
                );
            }
        }
        let response = dispatch_request(
            r#"{"id":1,"method":"capture-pane","params":{"id":"surface:"}}"#,
            &|command| panic!("empty alias dispatched: {command:?}"),
        );
        assert_eq!(
            response.error.as_ref().map(|error| error.code),
            Some(INVALID_PARAMS_CODE)
        );
    }

    #[test]
    fn workspace_changes_reject_unusable_targets_before_dispatch() {
        for method in [
            "workspace.close",
            "workspace.rename",
            "workspace.set_color",
            "workspace.set_group",
        ] {
            let mut unusable = vec![
                ("workspace_id", json!(" ")),
                ("workspace_id", Value::Null),
                ("workspace_id", json!("workspace:")),
                ("id", json!(" ")),
                ("id", Value::Null),
            ];
            if method != "workspace.rename" {
                unusable.push(("name", json!("other")));
            }
            for (key, value) in unusable {
                let mut params = json!({ "title": "t", "color": "blue", "group_id": "g" });
                params[key] = value;
                let response = dispatch_request(
                    &json!({ "method": method, "params": params }).to_string(),
                    &|command| panic!("unusable target dispatched: {command:?}"),
                );
                assert_eq!(
                    response.error.map(|error| error.code),
                    Some(INVALID_PARAMS_CODE),
                    "{method} {params}"
                );
            }
        }

        // The title of a rename is not a target.
        let response = dispatch_request(
            r#"{"method":"workspace.rename","params":{"name":"title"}}"#,
            &|command| match command {
                ControlCommand::RenameWorkspace {
                    target: WorkspaceTarget::Active,
                    title,
                    reply,
                } if title == "title" => reply.send(Ok(json!({}))).unwrap(),
                other => panic!("unexpected command: {other:?}"),
            },
        );
        assert_eq!(response.error, None);
    }

    #[test]
    fn terminal_routes_preserve_omitted_and_nonempty_explicit_targets() {
        for method in ["surface.send_text", "surface.send_key", "surface.read_text"] {
            for (target, expected) in [
                (None, None),
                (Some("surface:4:target"), Some("4:target")),
                (Some("missing-surface"), Some("missing-surface")),
            ] {
                let mut params = json!({ "text": "test", "key": "Enter" });
                if let Some(target) = target {
                    params["surface_id"] = json!(target);
                }
                let request = json!({ "id": 1, "method": method, "params": params });
                let response = dispatch_request(&request.to_string(), &|command| {
                    let (surface_hint, reply) = match command {
                        ControlCommand::SendText {
                            surface_hint,
                            reply,
                            ..
                        }
                        | ControlCommand::SendKey {
                            surface_hint,
                            reply,
                            ..
                        }
                        | ControlCommand::ReadSurfaceText {
                            surface_hint,
                            reply,
                            ..
                        } => (surface_hint, reply),
                        other => panic!("unexpected command: {other:?}"),
                    };
                    assert_eq!(surface_hint.as_deref(), expected, "{method}");
                    let _ = reply.send(Ok(json!({})));
                });
                assert_eq!(response.error, None);
            }
        }
    }

    #[test]
    fn read_text_route_accepts_capture_alias_and_surface_refs() {
        let response = dispatch_request(
            r#"{"id":1,"method":"capture-pane","params":{"surface_id":"surface:9:tab","scrollback":true,"lines":25}}"#,
            &|command| match command {
                ControlCommand::ReadSurfaceText {
                    target,
                    surface_hint,
                    scrollback,
                    lines,
                    reply,
                } => {
                    assert_eq!(target, WorkspaceTarget::Active);
                    assert_eq!(surface_hint, Some("9:tab".to_string()));
                    assert!(scrollback);
                    assert_eq!(lines, Some(25));
                    let _ = reply.send(Ok(json!({ "text": "ready" })));
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );

        assert_eq!(response.error, None);
        assert_eq!(response.result.expect("result")["text"], "ready");

        for invalid in [
            json!({ "scrollback": "yes" }),
            json!({ "lines": 0 }),
            json!({ "lines": -1 }),
            json!({ "lines": "10" }),
        ] {
            let response = dispatch_request(
                &json!({ "id": 1, "method": "surface.read_text", "params": invalid }).to_string(),
                &|command| panic!("invalid read_text options dispatched: {command:?}"),
            );
            assert_eq!(
                response.error.map(|error| error.code),
                Some(INVALID_PARAMS_CODE)
            );
        }
    }

    #[test]
    fn notification_route_preserves_surface_target() {
        let response = dispatch_request(
            r#"{"id":1,"method":"notification.create","params":{"workspace_id":"codex","surface_id":"surface:9:tab","title":"Done"}}"#,
            &|command| match command {
                ControlCommand::CreateNotification {
                    target,
                    surface_hint,
                    title,
                    reply,
                    ..
                } => {
                    assert_eq!(target, WorkspaceTarget::Name("codex".to_string()));
                    assert_eq!(surface_hint, Some("surface:9:tab".to_string()));
                    assert_eq!(title, "Done");
                    let _ = reply.send(Ok(json!({ "ok": true })));
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );

        assert_eq!(response.error, None);
        assert_eq!(response.result.expect("result")["ok"], true);
    }

    fn dispatched_gui_hook_request(method: &str, params: Value) -> GuiHookRequest {
        let seen = std::cell::RefCell::new(None);
        let response = dispatch_request(
            &json!({"method": method, "params": params}).to_string(),
            &|command| match command {
                ControlCommand::GuiHook { request, reply } => {
                    *seen.borrow_mut() = Some(request);
                    reply.send(Ok(json!({}))).unwrap();
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );
        assert_eq!(response.error, None, "{method} {params:?}");
        seen.into_inner().expect("gui hook request dispatched")
    }

    #[test]
    fn gui_hook_requests_parse_event_command_and_flags() {
        for method in ["gui_hook.list", "gui_hook.set", "gui_hook.clear"] {
            assert!(METHODS.contains(&method), "{method}");
        }
        assert_eq!(
            dispatched_gui_hook_request("gui_hook.list", json!({})),
            GuiHookRequest::List
        );
        assert_eq!(
            dispatched_gui_hook_request(
                "gui_hook.set",
                json!({"event": "on-workspace-create", "command": "new.sh --force", "show_terminal": true}),
            ),
            GuiHookRequest::Set {
                event: GuiHookEvent::OnWorkspaceCreate,
                update: GuiHookUpdate {
                    command: Some("new.sh --force".to_string()),
                    show_terminal: Some(true),
                    ..Default::default()
                },
            }
        );
        assert_eq!(
            dispatched_gui_hook_request(
                "gui_hook.set",
                json!({"hook": "on_workspace_delete", "enabled": false, "suppress_default": false}),
            ),
            GuiHookRequest::Set {
                event: GuiHookEvent::OnWorkspaceDelete,
                update: GuiHookUpdate {
                    enabled: Some(false),
                    suppress_default: Some(false),
                    ..Default::default()
                },
            }
        );
        assert_eq!(
            dispatched_gui_hook_request(
                "gui_hook.set",
                json!({"event": "after-workspace-delete", "command": "cleanup.sh", "show_terminal": true}),
            ),
            GuiHookRequest::Set {
                event: GuiHookEvent::AfterWorkspaceDelete,
                update: GuiHookUpdate {
                    command: Some("cleanup.sh".to_string()),
                    show_terminal: Some(true),
                    ..Default::default()
                },
            }
        );
        assert_eq!(
            dispatched_gui_hook_request("gui_hook.clear", json!({"event": "on-workspace-delete"})),
            GuiHookRequest::Clear {
                event: GuiHookEvent::OnWorkspaceDelete,
            }
        );
    }

    #[test]
    fn gui_hook_requests_reject_bad_params() {
        for (method, params) in [
            ("gui_hook.set", json!({"command": "x"})),
            (
                "gui_hook.set",
                json!({"event": "on-tab-create", "command": "x"}),
            ),
            ("gui_hook.set", json!({"event": "on-workspace-create"})),
            (
                "gui_hook.set",
                json!({"event": "on-workspace-create", "command": " "}),
            ),
            (
                "gui_hook.set",
                json!({"event": "on-workspace-create", "show_terminal": "yes"}),
            ),
            (
                "gui_hook.set",
                json!({"event": "on-workspace-create", "enabled": 0}),
            ),
            (
                "gui_hook.set",
                json!({"event": "after-workspace-create", "suppress_default": false}),
            ),
            ("gui_hook.clear", json!({})),
        ] {
            assert_eq!(
                group_request_error(method, params.clone()),
                INVALID_PARAMS_CODE,
                "{method} {params}"
            );
        }
    }

    #[test]
    fn gtk_bridge_commands_and_wire_aliases_match_protocol_registry() {
        for &canonical in &limux_protocol::methods::GTK_BRIDGE_COMMAND_NAMES {
            let parsed =
                parse_request(&json!({ "id": 1, "method": canonical, "params": {} }).to_string())
                    .expect("canonical GTK bridge request should parse");
            assert_eq!(parsed.method, canonical);

            let response = dispatch_request(
                &json!({ "id": 1, "method": canonical, "params": {} }).to_string(),
                &|command| command.respond(Ok(json!({}))),
            );
            assert_ne!(
                response.error.as_ref().map(|error| error.code),
                Some(UNKNOWN_METHOD_CODE),
                "GTK bridge method {canonical} returned unknown method"
            );
        }

        for spec in &limux_protocol::methods::ALL_METHOD_SPECS {
            if spec.in_gtk_bridge {
                for &alias in spec.wire_aliases {
                    let parsed = parse_request(
                        &json!({ "id": 1, "method": alias, "params": {} }).to_string(),
                    )
                    .expect("wire alias should parse");
                    assert_eq!(parsed.method, spec.name, "wire alias {alias}");

                    let response = dispatch_request(
                        &json!({ "id": 1, "method": alias, "params": {} }).to_string(),
                        &|command| command.respond(Ok(json!({}))),
                    );
                    assert_ne!(
                        response.error.as_ref().map(|error| error.code),
                        Some(UNKNOWN_METHOD_CODE),
                        "wire alias {alias} for {} returned unknown method",
                        spec.name
                    );
                }
            } else {
                let response = dispatch_request(
                    &json!({ "id": 1, "method": spec.name, "params": {} }).to_string(),
                    &|command| panic!("core-only method {} reached GTK: {command:?}", spec.name),
                );
                assert_eq!(
                    response.error.as_ref().map(|error| error.code),
                    Some(UNKNOWN_METHOD_CODE),
                    "core-only method {} should not be handled by GTK bridge",
                    spec.name
                );
            }

            for &subcommand in spec.cli_subcommands {
                if spec.wire_aliases.contains(&subcommand) {
                    continue;
                }
                let response = dispatch_request(
                    &json!({ "id": 1, "method": subcommand, "params": {} }).to_string(),
                    &|command| panic!("CLI-only subcommand {subcommand} reached GTK: {command:?}"),
                );
                assert_eq!(
                    response.error.as_ref().map(|error| error.code),
                    Some(UNKNOWN_METHOD_CODE),
                    "CLI-only subcommand {subcommand} should return UNKNOWN_METHOD_CODE on raw socket"
                );
            }
        }

        for cli_only in ["identify", "activate", "select-workspace"] {
            let response = dispatch_request(
                &json!({ "id": 1, "method": cli_only, "params": {} }).to_string(),
                &|command| panic!("CLI-only subcommand {cli_only} reached GTK: {command:?}"),
            );
            assert_eq!(
                response.error.as_ref().map(|error| error.code),
                Some(UNKNOWN_METHOD_CODE),
                "{cli_only}"
            );
        }
    }

    #[test]
    fn parity_and_browser_methods_are_advertised_and_validated() {
        for method in [
            "workspace.next",
            "workspace.previous",
            "workspace.last",
            "pane.swap",
            "pane.break",
            "pane.join",
            "pane.last",
            "pane.resize",
            "surface.clear_history",
            "browser.open_split",
            "browser.navigate",
            "browser.url.get",
            "browser.back",
            "browser.forward",
            "browser.reload",
        ] {
            assert!(METHODS.contains(&method), "{method}");
        }

        let swap = dispatch_request(
            r#"{"id":1,"method":"pane.swap","params":{"pane_id":"pane:1","target_pane_id":"pane:2"}}"#,
            &|command| match command {
                ControlCommand::SwapPanes {
                    first_pane_id,
                    second_pane_id,
                    reply,
                    ..
                } => {
                    assert_eq!(first_pane_id, "1");
                    assert_eq!(second_pane_id, "2");
                    reply.send(Ok(json!({ "ok": true }))).unwrap();
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );
        assert_eq!(swap.error, None);

        let resize = dispatch_request(
            r#"{"id":2,"method":"pane.resize","params":{"pane_id":"pane:3","direction":"down","amount":4}}"#,
            &|command| match command {
                ControlCommand::ResizePane {
                    pane_id,
                    direction,
                    amount,
                    reply,
                    ..
                } => {
                    assert_eq!(pane_id, "3");
                    assert_eq!(direction, PaneCreateDirection::Down);
                    assert_eq!(amount, 4);
                    reply.send(Ok(json!({ "ok": true }))).unwrap();
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );
        assert_eq!(resize.error, None);

        let nav = dispatch_request(
            r#"{"id":3,"method":"browser.navigate","params":{"surface_id":"surface:4:tab","url":"https://example.com/docs"}}"#,
            &|command| match command {
                ControlCommand::BrowserAction {
                    surface_hint,
                    action: BrowserControlAction::Navigate { url },
                    reply,
                    ..
                } => {
                    assert_eq!(surface_hint.as_deref(), Some("4:tab"));
                    assert_eq!(url, "https://example.com/docs");
                    reply.send(Ok(json!({ "ok": true }))).unwrap();
                }
                other => panic!("unexpected command: {other:?}"),
            },
        );
        assert_eq!(nav.error, None);

        for (method, params) in [
            ("pane.swap", json!({ "pane_id": "1" })),
            ("pane.join", json!({ "pane_id": "1" })),
            ("pane.resize", json!({ "direction": "right" })),
            ("pane.resize", json!({ "pane_id": "1", "amount": 0 })),
            ("browser.navigate", json!({})),
            ("browser.navigate", json!({ "url": "https://" })),
            ("browser.open_split", json!({ "url": "bad url" })),
        ] {
            let response = dispatch_request(
                &json!({ "method": method, "params": params }).to_string(),
                &|command| panic!("invalid params reached GTK: {command:?}"),
            );
            assert_eq!(
                response.error.map(|error| error.code),
                Some(INVALID_PARAMS_CODE),
                "{method}"
            );
        }
    }

    #[test]
    fn command_needs_browser_sandbox_covers_browser_creation_and_actions() {
        let (tx, _rx) = std::sync::mpsc::channel();
        assert!(command_needs_browser_sandbox(
            &ControlCommand::CreateSurface {
                target: WorkspaceTarget::Active,
                pane_hint: None,
                browser: true,
                url: None,
                reply: tx.clone(),
            }
        ));
        assert!(!command_needs_browser_sandbox(
            &ControlCommand::CreateSurface {
                target: WorkspaceTarget::Active,
                pane_hint: None,
                browser: false,
                url: None,
                reply: tx.clone(),
            }
        ));
        assert!(command_needs_browser_sandbox(&ControlCommand::CreatePane {
            request: CreatePaneRequest {
                target: WorkspaceTarget::Active,
                source_pane_id: None,
                source_surface_id: None,
                direction: PaneCreateDirection::Right,
                pane_type: PaneCreateType::Browser,
                command: None,
                url: None,
            },
            reply: tx.clone(),
        }));
        assert!(!command_needs_browser_sandbox(
            &ControlCommand::CreatePane {
                request: CreatePaneRequest {
                    target: WorkspaceTarget::Active,
                    source_pane_id: None,
                    source_surface_id: None,
                    direction: PaneCreateDirection::Right,
                    pane_type: PaneCreateType::Terminal,
                    command: None,
                    url: None,
                },
                reply: tx.clone(),
            }
        ));
        assert!(command_needs_browser_sandbox(
            &ControlCommand::BrowserOpenSplit {
                target: WorkspaceTarget::Active,
                surface_hint: None,
                url: None,
                reply: tx.clone(),
            }
        ));
        assert!(command_needs_browser_sandbox(
            &ControlCommand::BrowserAction {
                target: WorkspaceTarget::Active,
                surface_hint: None,
                action: BrowserControlAction::Reload,
                reply: tx,
            }
        ));
    }

    #[test]
    fn control_server_handle_serves_requests_and_unlinks_socket_on_stop() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let primary_path = temp_dir.path().join("limux.sock");
        let dispatch: CommandDispatcher = Arc::new(|command, _| {
            if let ControlCommand::Identify { reply, .. } = command {
                let _ = reply.send(Ok(json!({ "ok": true })));
            }
        });
        let policy = SocketBindPolicy {
            mode: SocketMode::Runtime,
            owner_only: true,
            allow_instance_fallback: true,
            retry_timeout: Duration::from_millis(200),
            retry_interval: Duration::from_millis(10),
        };

        let mut server = start_with_policy(
            &primary_path,
            policy,
            SocketControlMode::AllowAll,
            Arc::clone(&dispatch),
        )
        .expect("start primary control server");
        assert_eq!(server.socket_path(), primary_path.as_path());
        assert!(!server.is_fallback());
        assert!(primary_path.exists());

        // Verify a live client gets a response over the bound socket.
        let mut client = UnixStream::connect(server.socket_path()).expect("connect client");
        writeln!(
            client,
            r#"{{"id":"1","method":"system.identify","params":{{}}}}"#
        )
        .expect("write request");
        client.flush().expect("flush request");
        let mut reader = io::BufReader::new(client);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read response");
        let response: V2Response = serde_json::from_str(&line).expect("parse response");
        assert!(response.ok, "unexpected error response: {response:?}");

        // While primary is running, a second host falls back to an instance socket.
        let fallback_policy = SocketBindPolicy {
            mode: SocketMode::Runtime,
            owner_only: true,
            allow_instance_fallback: true,
            retry_timeout: Duration::from_millis(30),
            retry_interval: Duration::from_millis(10),
        };
        let mut second = start_with_policy(
            &primary_path,
            fallback_policy,
            SocketControlMode::AllowAll,
            Arc::clone(&dispatch),
        )
        .expect("start fallback control server");
        assert!(second.is_fallback());
        assert_ne!(second.socket_path(), primary_path.as_path());
        let second_path = second.socket_path().to_path_buf();
        assert!(second_path.exists());

        // Stopping the second server removes only its own socket, never the primary's.
        second.stop();
        assert!(!second_path.exists());
        assert!(primary_path.exists());

        // Stopping the primary server unlinks the primary socket cleanly.
        server.stop();
        assert!(!primary_path.exists());
    }
}
