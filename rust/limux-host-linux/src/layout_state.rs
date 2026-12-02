use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::workspace_color::WorkspaceColor;

pub const SESSION_VERSION: u32 = 1;
pub const PERSISTENCE_DIR_NAME: &str = "limux";
pub const SESSION_FILE_NAME: &str = "session.json";
pub const LEGACY_WORKSPACES_FILE_NAME: &str = "workspaces.json";
pub const DEFAULT_SIDEBAR_WIDTH: i32 = 220;
pub const DEFAULT_SPLIT_RATIO: f64 = 0.5;
const MIN_SPLIT_RATIO: f64 = 0.02;
const MAX_SPLIT_RATIO: f64 = 0.98;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionLoadSource {
    Canonical,
    Legacy,
    Empty,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedSession {
    pub state: AppSessionState,
    pub source: SessionLoadSource,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SidebarState {
    #[serde(default = "default_sidebar_visible")]
    pub visible: bool,
    #[serde(default = "default_sidebar_width")]
    pub width: i32,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct AppSessionState {
    #[serde(default = "default_session_version")]
    pub version: u32,
    #[serde(default)]
    pub active_workspace_index: usize,
    #[serde(default = "default_top_bar_visible")]
    pub top_bar_visible: bool,
    #[serde(default)]
    pub sidebar: SidebarState,
    #[serde(default)]
    pub workspaces: Vec<WorkspaceState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<WorkspaceGroupState>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct WorkspaceState {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub folder_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autostart_command: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::workspace_color::deserialize_option"
    )]
    pub color: Option<WorkspaceColor>,
    /// The sidebar group this workspace belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub layout: LayoutNodeState,
}

/// A sidebar workspace group. Members name it through `WorkspaceState::group_id`;
/// `position` is its top-level sidebar index, which only places an empty group.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct WorkspaceGroupState {
    pub id: String,
    pub name: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::workspace_color::deserialize_option"
    )]
    pub color: Option<WorkspaceColor>,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default)]
    pub position: usize,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LayoutNodeState {
    Pane(PaneState),
    Split(SplitState),
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct SplitState {
    pub orientation: SplitOrientation,
    #[serde(default = "default_split_ratio")]
    pub ratio: f64,
    pub start: Box<LayoutNodeState>,
    pub end: Box<LayoutNodeState>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SplitOrientation {
    Horizontal,
    Vertical,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct PaneState {
    #[serde(default)]
    pub pane_id: Option<u32>,
    #[serde(default)]
    pub active_tab_id: Option<String>,
    #[serde(default)]
    pub tabs: Vec<TabState>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct TabState {
    pub id: String,
    #[serde(default)]
    pub custom_name: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(flatten)]
    pub content: TabContentState,
}

pub use limux_control::agent_sessions::{
    AgentKind as RestorableAgentKind, AgentLaunchCommand as AgentLaunchCommandState,
};

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct RestorableAgentState {
    pub kind: RestorableAgentKind,
    pub session_id: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub launch_command: Option<AgentLaunchCommandState>,
    #[serde(default)]
    pub restore_on_startup: bool,
}

impl RestorableAgentState {
    pub fn resume_command(&self) -> Option<String> {
        if !self.restore_on_startup {
            return None;
        }
        build_resume_command(
            self.kind,
            &self.session_id,
            self.launch_command.as_ref(),
            self.cwd.as_deref(),
        )
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "tab_kind", rename_all = "snake_case")]
pub enum TabContentState {
    Terminal {
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        agent: Option<RestorableAgentState>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ssh: Option<Box<crate::ssh_session::SshConnection>>,
    },
    Browser {
        #[serde(default)]
        uri: Option<String>,
    },
    Keybinds {},
    Settings {},
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LegacySavedWorkspace {
    pub name: String,
    pub favorite: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub folder_path: Option<String>,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            visible: default_sidebar_visible(),
            width: default_sidebar_width(),
        }
    }
}

impl Default for AppSessionState {
    fn default() -> Self {
        Self {
            version: default_session_version(),
            active_workspace_index: 0,
            top_bar_visible: default_top_bar_visible(),
            sidebar: SidebarState::default(),
            workspaces: Vec::new(),
            groups: Vec::new(),
        }
    }
}

impl PaneState {
    pub fn ssh(connection: crate::ssh_session::SshConnection) -> Self {
        let mut pane = Self::fallback(None);
        if let TabContentState::Terminal { ssh, .. } = &mut pane.tabs[0].content {
            *ssh = Some(Box::new(connection));
        }
        pane
    }

    pub fn fallback(working_directory: Option<&str>) -> Self {
        let tab = TabState::terminal(new_tab_id(), working_directory);
        Self {
            pane_id: None,
            active_tab_id: Some(tab.id.clone()),
            tabs: vec![tab],
        }
    }

    pub fn browser_only(uri: Option<&str>) -> Self {
        let tab = TabState::browser(new_tab_id(), uri);
        Self {
            pane_id: None,
            active_tab_id: Some(tab.id.clone()),
            tabs: vec![tab],
        }
    }
}

impl TabState {
    pub fn terminal(id: impl Into<String>, cwd: Option<&str>) -> Self {
        Self {
            id: id.into(),
            custom_name: None,
            pinned: false,
            content: TabContentState::Terminal {
                cwd: cwd.map(|value| value.to_string()),
                agent: None,
                ssh: None,
            },
        }
    }

    pub fn browser(id: impl Into<String>, uri: Option<&str>) -> Self {
        Self {
            id: id.into(),
            custom_name: None,
            pinned: false,
            content: TabContentState::Browser {
                uri: uri.map(|value| value.to_string()),
            },
        }
    }
}

pub fn persistence_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LIMUX_SESSION_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }

    if let Some(data_dir) = dirs::data_dir() {
        return data_dir.join(PERSISTENCE_DIR_NAME);
    }

    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share").join(PERSISTENCE_DIR_NAME)
}

pub fn canonical_session_path_in(dir: &Path) -> PathBuf {
    dir.join(SESSION_FILE_NAME)
}

pub fn legacy_workspaces_path_in(dir: &Path) -> PathBuf {
    dir.join(LEGACY_WORKSPACES_FILE_NAME)
}

pub fn load_session() -> LoadedSession {
    load_session_from_dir(&persistence_dir())
}

pub fn load_session_from_dir(dir: &Path) -> LoadedSession {
    let canonical_path = canonical_session_path_in(dir);
    if canonical_path.exists() {
        let state = fs::read_to_string(&canonical_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<AppSessionState>(&raw).ok())
            .map(normalize_session)
            .unwrap_or_default();
        return LoadedSession {
            state,
            source: SessionLoadSource::Canonical,
        };
    }

    let legacy_path = legacy_workspaces_path_in(dir);
    if legacy_path.exists() {
        let state = fs::read_to_string(&legacy_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<LegacySavedWorkspace>>(&raw).ok())
            .map(AppSessionState::from_legacy)
            .unwrap_or_default();
        return LoadedSession {
            state,
            source: SessionLoadSource::Legacy,
        };
    }

    LoadedSession {
        state: AppSessionState::default(),
        source: SessionLoadSource::Empty,
    }
}

pub fn save_session_atomic_in(dir: &Path, state: &AppSessionState) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = canonical_session_path_in(dir);
    save_session_atomic_to(&path, state)
}

pub(crate) fn save_session_atomic_to(path: &Path, state: &AppSessionState) -> io::Result<PathBuf> {
    // Write to a sibling temp file first so a crash never leaves a truncated canonical session.
    let temp_path = temp_session_path(path);
    let normalized = normalize_session(state.clone());
    let json = serde_json::to_vec_pretty(&normalized)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    match fs::remove_file(&temp_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let mut temp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp_path)?;
    temp_file.write_all(&json)?;
    drop(temp_file);
    fs::rename(&temp_path, path)?;
    Ok(path.to_path_buf())
}

pub fn clamp_split_ratio(ratio: f64) -> f64 {
    if !ratio.is_finite() {
        return DEFAULT_SPLIT_RATIO;
    }
    ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
}

pub fn split_ratio_from_position(position: i32, total_size: i32) -> f64 {
    if total_size <= 0 {
        return DEFAULT_SPLIT_RATIO;
    }
    clamp_split_ratio(position as f64 / total_size as f64)
}

pub fn snapshot_split_ratio(position: i32, total_size: i32, stored_ratio: Option<f64>) -> f64 {
    if total_size <= 0 {
        return stored_ratio
            .map(clamp_split_ratio)
            .unwrap_or(DEFAULT_SPLIT_RATIO);
    }
    split_ratio_from_position(position, total_size)
}

pub fn split_position_from_ratio(ratio: f64, total_size: i32) -> i32 {
    if total_size <= 0 {
        return 0;
    }
    (clamp_split_ratio(ratio) * total_size as f64).round() as i32
}

/// Keeps both children of a split at or above their minimum extent, so GTK
/// never has to shift a shrunk child out of view (it allocates the minimum
/// and clips the side away from the handle, hiding a pane's tab bar). Left
/// unchanged when the split is too small to fit both minimums.
pub fn clamp_split_position(position: i32, start_min: i32, end_min: i32, max_position: i32) -> i32 {
    if start_min + end_min > max_position {
        return position;
    }
    position.clamp(start_min, max_position - end_min)
}

/// Minimum extent of a nested split from its children's minimums: stacked
/// along the split's own orientation (plus the handle), side by side across.
pub fn nested_split_min_extent(start_min: i32, end_min: i32, along: bool, handle: i32) -> i32 {
    if along {
        start_min + end_min + handle
    } else {
        start_min.max(end_min)
    }
}

pub fn normalize_session(mut state: AppSessionState) -> AppSessionState {
    state.version = SESSION_VERSION;
    state.sidebar.width = state.sidebar.width.max(DEFAULT_SIDEBAR_WIDTH);
    if state.workspaces.is_empty() {
        state.active_workspace_index = 0;
    } else if state.active_workspace_index >= state.workspaces.len() {
        state.active_workspace_index = state.workspaces.len() - 1;
    }
    for workspace in &mut state.workspaces {
        normalize_layout(
            &mut workspace.layout,
            workspace
                .folder_path
                .as_deref()
                .or(workspace.cwd.as_deref()),
        );
    }
    state
}

pub fn normalize_layout(layout: &mut LayoutNodeState, working_directory: Option<&str>) {
    match layout {
        LayoutNodeState::Pane(pane) => {
            if pane.tabs.is_empty() {
                *pane = PaneState::fallback(working_directory);
                return;
            }
            let mut active_exists = false;
            for tab in &pane.tabs {
                if pane.active_tab_id.as_deref() == Some(tab.id.as_str()) {
                    active_exists = true;
                    break;
                }
            }
            if !active_exists {
                pane.active_tab_id = pane.tabs.first().map(|tab| tab.id.clone());
            }
        }
        LayoutNodeState::Split(split) => {
            split.ratio = clamp_split_ratio(split.ratio);
            normalize_layout(&mut split.start, working_directory);
            normalize_layout(&mut split.end, working_directory);
        }
    }
}

impl AppSessionState {
    pub fn from_legacy(workspaces: Vec<LegacySavedWorkspace>) -> Self {
        let workspaces = workspaces
            .into_iter()
            .map(|workspace| {
                let working_directory = workspace
                    .folder_path
                    .as_deref()
                    .or(workspace.cwd.as_deref());
                let tab = TabState::terminal(new_tab_id(), working_directory);
                WorkspaceState {
                    id: None,
                    name: workspace.name,
                    favorite: workspace.favorite,
                    cwd: workspace.cwd,
                    folder_path: workspace.folder_path,
                    autostart_command: None,
                    color: None,
                    group_id: None,
                    // Legacy files only knew "workspace exists"; rehydrate a fresh terminal at the
                    // last known directory instead of pretending process state can be restored.
                    layout: LayoutNodeState::Pane(PaneState {
                        active_tab_id: Some(tab.id.clone()),
                        pane_id: None,
                        tabs: vec![tab],
                    }),
                }
            })
            .collect();
        normalize_session(Self {
            workspaces,
            ..Self::default()
        })
    }
}

#[derive(serde::Deserialize)]
struct HookSessionRecord {
    session_id: String,
    workspace_id: String,
    surface_id: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    launch_command: Option<AgentLaunchCommandState>,
    updated_at: f64,
}

#[derive(serde::Deserialize)]
struct HookSessionFile {
    #[serde(default)]
    sessions: BTreeMap<String, HookSessionRecord>,
    #[serde(default)]
    ended_sessions: Vec<EndedHookSession>,
    #[serde(default)]
    pending_sweeps: Vec<PendingSweep>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct EndedHookSession {
    session_id: String,
    surface_id: String,
}

/// A session ended in terminal `tab`, but the CLI could not yet end the older
/// sessions other agents recorded there (last seen by `up_to`).
#[derive(Clone, Debug, serde::Deserialize)]
struct PendingSweep {
    tab: String,
    up_to: f64,
}

#[derive(Clone, Debug, Default)]
pub struct RestorableAgentIndex {
    by_surface: HashMap<(String, String), (RestorableAgentState, f64)>,
    by_any_workspace_surface: HashMap<String, Option<(RestorableAgentState, f64)>>,
    by_tab_id: HashMap<String, Option<(RestorableAgentState, f64)>>,
    ended_sessions: HashSet<EndedAgentBindingKey>,
}

impl RestorableAgentIndex {
    pub fn load() -> Self {
        let index = Self::load_from_dir(&agent_hook_state_dir());
        sync_cached_ended_agent_bindings(&index);
        index
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        let mut index = Self::default();
        let files: Vec<(RestorableAgentKind, HookSessionFile)> = RestorableAgentKind::ALL
            .into_iter()
            .filter_map(|kind| {
                let raw = fs::read_to_string(dir.join(kind.hook_session_file_name())).ok()?;
                Some((kind, serde_json::from_str(&raw).ok()?))
            })
            .collect();
        let pending_sweeps: Vec<&PendingSweep> = files
            .iter()
            .flat_map(|(_, file)| &file.pending_sweeps)
            .collect();
        for (kind, file) in files.iter().map(|(kind, file)| (*kind, file)) {
            for record in &file.ended_sessions {
                let session_id = record.session_id.trim();
                let tab_id = surface_tab_id(record.surface_id.trim());
                index
                    .ended_sessions
                    .insert((kind, session_id.to_string(), tab_id.to_string()));
            }
            for record in file.sessions.values() {
                let Some(session_id) = normalized_str(&record.session_id) else {
                    continue;
                };
                let Some(workspace_id) = normalized_str(&record.workspace_id) else {
                    continue;
                };
                let Some(surface_id) = normalized_str(&record.surface_id) else {
                    continue;
                };
                let tab_id = surface_tab_id(&surface_id);
                if index.session_ended(kind, &session_id, tab_id)
                    || pending_sweeps
                        .iter()
                        .any(|sweep| sweep.tab == tab_id && record.updated_at <= sweep.up_to)
                {
                    continue;
                }
                let key = (workspace_id, surface_id);
                if index
                    .by_surface
                    .get(&key)
                    .is_some_and(|(_, updated_at)| *updated_at > record.updated_at)
                {
                    continue;
                }
                index.by_surface.insert(
                    key,
                    (
                        RestorableAgentState {
                            kind,
                            session_id,
                            cwd: record.cwd.clone(),
                            launch_command: record.launch_command.clone(),
                            restore_on_startup: true,
                        },
                        record.updated_at,
                    ),
                );
            }
        }
        index.index_moved_surfaces();
        index
    }

    /// Find a moved tab by its surface or tab id alone. Only the newest session
    /// of each surface counts, so a tab's earlier sessions do not make it
    /// ambiguous.
    fn index_moved_surfaces(&mut self) {
        for ((_, surface_id), newest) in &self.by_surface {
            self.by_any_workspace_surface
                .entry(surface_id.clone())
                .and_modify(|candidate| *candidate = None)
                .or_insert_with(|| Some(newest.clone()));
            if let Some((_, tab_id)) = surface_id.rsplit_once(':') {
                self.by_tab_id
                    .entry(tab_id.to_string())
                    .and_modify(|candidate| *candidate = None)
                    .or_insert_with(|| Some(newest.clone()));
            }
        }
    }

    pub fn agent_for_surface(
        &self,
        workspace_id: &str,
        pane_id: Option<u32>,
        tab_id: &str,
    ) -> Option<RestorableAgentState> {
        let surface_id = pane_id.map(|pane_id| format!("{pane_id}:{tab_id}"));
        surface_id
            .as_ref()
            .and_then(|surface_id| {
                self.by_surface
                    .get(&(workspace_id.to_string(), surface_id.clone()))
                    .or_else(|| {
                        self.by_any_workspace_surface
                            .get(surface_id)
                            .and_then(|candidate| candidate.as_ref())
                    })
            })
            .or_else(|| {
                self.by_tab_id
                    .get(tab_id)
                    .and_then(|candidate| candidate.as_ref())
            })
            .map(|(agent, _)| agent.clone())
    }

    fn session_ended(&self, kind: RestorableAgentKind, session_id: &str, tab_id: &str) -> bool {
        if self.ended_sessions.is_empty() {
            return false;
        }
        self.ended_sessions
            .contains(&(kind, session_id.trim().to_string(), tab_id.to_string()))
    }
}

fn surface_tab_id(surface_id: &str) -> &str {
    surface_id.rsplit(':').next().unwrap_or(surface_id)
}

type EndedAgentBindingKey = (RestorableAgentKind, String, String);

fn cached_ended_agent_bindings() -> &'static Mutex<HashSet<EndedAgentBindingKey>> {
    static ENDED: OnceLock<Mutex<HashSet<EndedAgentBindingKey>>> = OnceLock::new();
    ENDED.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn sync_cached_ended_agent_bindings(index: &RestorableAgentIndex) {
    let Ok(mut guard) = cached_ended_agent_bindings().lock() else {
        return;
    };
    guard.clear();
    for key in &index.ended_sessions {
        if !key.1.is_empty() && !key.2.is_empty() {
            guard.insert(key.clone());
        }
    }
    for ((_, surface_id), (active, _)) in &index.by_surface {
        let session_id = active.session_id.trim();
        let tab_id = surface_tab_id(surface_id.trim());
        guard.remove(&(active.kind, session_id.to_string(), tab_id.to_string()));
    }
}

pub(crate) fn is_cached_ended_agent_binding(
    kind: RestorableAgentKind,
    session_id: &str,
    tab_id: &str,
) -> bool {
    let Ok(guard) = cached_ended_agent_bindings().lock() else {
        return false;
    };
    guard.contains(&(
        kind,
        session_id.trim().to_string(),
        tab_id.trim().to_string(),
    ))
}

pub(crate) fn attach_restorable_agents_to_session(
    session: &mut AppSessionState,
    index: &RestorableAgentIndex,
) {
    for workspace in &mut session.workspaces {
        attach_restorable_agents_to_layout(
            &mut workspace.layout,
            workspace.id.as_deref().unwrap_or(""),
            index,
        );
    }
}

pub fn attach_restorable_agents_to_layout(
    layout: &mut LayoutNodeState,
    workspace_id: &str,
    index: &RestorableAgentIndex,
) {
    match layout {
        LayoutNodeState::Pane(pane) => {
            for tab in &mut pane.tabs {
                if let TabContentState::Terminal { agent, .. } = &mut tab.content {
                    if agent.as_ref().is_some_and(|agent| {
                        index.session_ended(agent.kind, &agent.session_id, &tab.id)
                    }) {
                        *agent = None;
                    }
                    if agent
                        .as_ref()
                        .is_some_and(|agent| !agent.restore_on_startup)
                    {
                        continue;
                    }
                    if let Some(restored_agent) =
                        index.agent_for_surface(workspace_id, pane.pane_id, &tab.id)
                    {
                        *agent = Some(restored_agent);
                    }
                }
            }
        }
        LayoutNodeState::Split(split) => {
            attach_restorable_agents_to_layout(&mut split.start, workspace_id, index);
            attach_restorable_agents_to_layout(&mut split.end, workspace_id, index);
        }
    }
}

fn agent_hook_state_dir() -> PathBuf {
    if let Some(dir) =
        std::env::var_os("LIMUX_AGENT_HOOK_STATE_DIR").filter(|value| !value.is_empty())
    {
        return PathBuf::from(dir);
    }
    if let Some(dir) = dirs::state_dir() {
        return dir.join(PERSISTENCE_DIR_NAME);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local/state")
        .join(PERSISTENCE_DIR_NAME)
}

fn temp_session_path(path: &Path) -> PathBuf {
    let temp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(SESSION_FILE_NAME),
        std::process::id()
    );
    path.with_file_name(temp_name)
}

fn default_session_version() -> u32 {
    SESSION_VERSION
}

fn default_sidebar_visible() -> bool {
    true
}

fn default_top_bar_visible() -> bool {
    true
}

fn default_sidebar_width() -> i32 {
    DEFAULT_SIDEBAR_WIDTH
}

fn default_split_ratio() -> f64 {
    DEFAULT_SPLIT_RATIO
}

/// Tab ids must be unique across the whole session: a tab can move between panes and
/// workspaces, and panes look tabs up by id (issue #201).
pub(crate) fn new_tab_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Give a fresh id to every tab whose id already appeared earlier in the session, keeping
/// the pane's active tab. Sessions saved before tab ids were unique start every workspace
/// at "terminal-0". Returns whether any id changed.
pub(crate) fn dedup_tab_ids(state: &mut AppSessionState) -> bool {
    fn dedup(layout: &mut LayoutNodeState, seen: &mut std::collections::HashSet<String>) -> bool {
        match layout {
            LayoutNodeState::Pane(pane) => {
                let mut changed = false;
                let mut active_kept = false;
                let mut active_renamed_to = None;
                for tab in &mut pane.tabs {
                    let active = pane.active_tab_id.as_deref() == Some(tab.id.as_str());
                    if seen.insert(tab.id.clone()) {
                        active_kept |= active;
                        continue;
                    }
                    let id = new_tab_id();
                    seen.insert(id.clone());
                    if active && active_renamed_to.is_none() {
                        active_renamed_to = Some(id.clone());
                    }
                    tab.id = id;
                    changed = true;
                }
                if let Some(renamed) = active_renamed_to.filter(|_| !active_kept) {
                    pane.active_tab_id = Some(renamed);
                }
                changed
            }
            LayoutNodeState::Split(split) => {
                let start = dedup(&mut split.start, seen);
                dedup(&mut split.end, seen) || start
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut changed = false;
    for workspace in &mut state.workspaces {
        changed |= dedup(&mut workspace.layout, &mut seen);
    }
    changed
}

fn build_resume_command(
    kind: RestorableAgentKind,
    session_id: &str,
    launch: Option<&AgentLaunchCommandState>,
    cwd: Option<&str>,
) -> Option<String> {
    let session_id = normalized_str(session_id)?;
    let (cwd, run_command) =
        limux_control::agent_sessions::build_resume_invocation(kind, &session_id, launch, cwd)?;
    Some(wrap_restored_agent_command(
        kind,
        &session_id,
        cwd.as_deref(),
        &run_command,
    ))
}

/// Run the agent, forget its session once it ends, and leave a login shell. The
/// session stays saved when its directory is missing or the agent did not start
/// (126 and 127), so a later launch can still restore it.
fn wrap_restored_agent_command(
    kind: RestorableAgentKind,
    session_id: &str,
    cwd: Option<&str>,
    run_command: &str,
) -> String {
    let payload = format!(
        "{{\"session_id\":{},\"hook_event_name\":\"Cleanup\"}}",
        serde_json::to_string(session_id).unwrap_or_else(|_| "\"\"".to_string())
    );
    let cleanup = format!(
        "printf %s {} | {} --json hooks {} cleanup >/dev/null 2>&1 || true",
        limux_control::agent_sessions::shell_single_quote(&payload),
        limux_control::agent_sessions::shell_single_quote(&limux_cli_executable()),
        kind.store_name()
    );
    let run = format!("{run_command}; limux_agent_status=$?");
    let run = match cwd {
        Some(cwd) => format!(
            "if cd {}; then {run}; else limux_agent_status=127; fi",
            limux_control::agent_sessions::shell_single_quote(cwd)
        ),
        None => run,
    };
    format!(
        "{run}; case $limux_agent_status in 126|127) ;; *) {cleanup} ;; esac; exec \"${{SHELL:-/bin/sh}}\" -l"
    )
}

fn limux_cli_executable() -> String {
    if let Some(path) = limux_control::flatpak::host_cli_executable() {
        return path.to_string_lossy().into_owned();
    }
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            limux_cli_candidates(&path)
                .into_iter()
                .find(|candidate| candidate.exists())
        })
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|| "limux".to_string())
}

fn limux_cli_candidates(exe: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(dir) = exe.parent() {
        candidates.push(dir.join("limux-cli"));

        #[cfg(test)]
        if let Some(test_cli) = cargo_test_profile_limux_cli(exe) {
            if !candidates.contains(&test_cli) {
                candidates.push(test_cli);
            }
        }

        if let Some(libexec_dir) = dir.parent() {
            if let Some(prefix) = libexec_dir.parent() {
                candidates.push(prefix.join("bin/limux"));
            }
        }
    }

    candidates.push(PathBuf::from("limux"));
    candidates
}

#[cfg(test)]
fn cargo_test_profile_limux_cli(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    if dir.file_name().is_some_and(|name| name == "deps") {
        return Some(dir.parent()?.join("limux-cli"));
    }
    if dir.file_name().is_some_and(|name| name == "out") {
        for ancestor in dir.ancestors().skip(1).take(4) {
            if ancestor.file_name().is_some_and(|name| name == "build") {
                return Some(ancestor.parent()?.join("limux-cli"));
            }
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn test_limux_cli_path_from_exe(exe: &Path) -> PathBuf {
    cargo_test_profile_limux_cli(exe).unwrap_or_else(|| {
        exe.parent()
            .unwrap_or_else(|| Path::new("."))
            .join("limux-cli")
    })
}

#[cfg(test)]
pub(crate) fn test_limux_cli_path() -> PathBuf {
    let exe = std::env::current_exe().expect("current test executable");
    test_limux_cli_path_from_exe(&exe)
}

fn normalized_str(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;
    use tempfile::tempdir;

    static ENV_TEST_LOCK: Mutex<()> = Mutex::new(());
    static ENDED_CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: &'static str,
        old: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let old = std::env::var_os(key);
            match value {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(value) => unsafe { std::env::set_var(self.key, value) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[test]
    fn persistence_dir_honors_limux_session_dir_and_ignores_empty_override() {
        let _lock = ENV_TEST_LOCK.lock().expect("env test lock");
        let _xdg = EnvGuard::set("XDG_DATA_HOME", Some("/tmp/limux-xdg-data"));
        let _home = EnvGuard::set("HOME", Some("/tmp/limux-home"));
        let _session_dir = EnvGuard::set("LIMUX_SESSION_DIR", Some("/tmp/custom-limux-session"));

        assert_eq!(
            persistence_dir(),
            PathBuf::from("/tmp/custom-limux-session")
        );

        let _empty_session_dir = EnvGuard::set("LIMUX_SESSION_DIR", Some(""));
        assert_eq!(
            persistence_dir(),
            PathBuf::from("/tmp/limux-xdg-data").join(PERSISTENCE_DIR_NAME)
        );
    }

    #[test]
    fn persistence_dir_uses_xdg_data_home_directly() {
        let _lock = ENV_TEST_LOCK.lock().expect("env test lock");
        let _session_dir = EnvGuard::set("LIMUX_SESSION_DIR", None);
        let _xdg = EnvGuard::set("XDG_DATA_HOME", Some("/tmp/limux-xdg-data"));
        let _home = EnvGuard::set("HOME", Some("/tmp/limux-home"));

        assert_eq!(
            persistence_dir(),
            PathBuf::from("/tmp/limux-xdg-data").join(PERSISTENCE_DIR_NAME)
        );
    }

    #[test]
    fn persistence_dir_falls_back_to_home_local_share_when_data_dir_missing() {
        let _lock = ENV_TEST_LOCK.lock().expect("env test lock");
        let _session_dir = EnvGuard::set("LIMUX_SESSION_DIR", None);
        let _xdg = EnvGuard::set("XDG_DATA_HOME", None);
        let _home = EnvGuard::set("HOME", Some("/tmp/limux-home"));

        assert_eq!(
            persistence_dir(),
            PathBuf::from("/tmp/limux-home/.local/share").join(PERSISTENCE_DIR_NAME)
        );
    }

    #[test]
    fn limux_cli_candidates_cover_installed_and_dev_layouts() {
        let installed = Path::new("/usr/libexec/limux/limux-host");
        let candidates = limux_cli_candidates(installed);
        assert!(candidates.contains(&PathBuf::from("/usr/bin/limux")));

        let dev = Path::new("/repo/target/debug/limux");
        let candidates = limux_cli_candidates(dev);
        assert!(candidates.contains(&PathBuf::from("/repo/target/debug/limux-cli")));
        assert!(candidates.contains(&PathBuf::from("limux")));
    }

    #[test]
    fn test_limux_cli_path_handles_deps_and_cargo_build_dir_layouts() {
        let deps_bin = Path::new("/repo/target/release/deps/limux-89e919ff7179bb04");
        assert_eq!(
            test_limux_cli_path_from_exe(deps_bin),
            PathBuf::from("/repo/target/release/limux-cli")
        );
        assert!(limux_cli_candidates(deps_bin)
            .contains(&PathBuf::from("/repo/target/release/limux-cli")));

        let cargo_1_100_bin = Path::new(
            "/repo/target/release/build/limux-host-linux/7d6eb6e61a9954d1/out/limux-89e919ff7179bb04",
        );
        assert_eq!(
            test_limux_cli_path_from_exe(cargo_1_100_bin),
            PathBuf::from("/repo/target/release/limux-cli")
        );
        assert!(limux_cli_candidates(cargo_1_100_bin)
            .contains(&PathBuf::from("/repo/target/release/limux-cli")));

        let hashed_build_bin = Path::new(
            "/repo/target/debug/build/limux-host-linux-7d6eb6e61a9954d1/out/limux-89e919ff7179bb04",
        );
        assert_eq!(
            test_limux_cli_path_from_exe(hashed_build_bin),
            PathBuf::from("/repo/target/debug/limux-cli")
        );
    }

    #[test]
    fn load_prefers_canonical_session_over_legacy() {
        let dir = tempdir().expect("tempdir");
        let canonical_path = canonical_session_path_in(dir.path());
        let legacy_path = legacy_workspaces_path_in(dir.path());

        let canonical = AppSessionState {
            workspaces: vec![WorkspaceState {
                id: Some("11111111-1111-4111-8111-111111111111".to_string()),
                name: "canonical".to_string(),
                favorite: true,
                cwd: Some("/canonical".to_string()),
                folder_path: Some("/canonical".to_string()),
                autostart_command: None,
                color: None,
                group_id: None,
                layout: LayoutNodeState::Pane(PaneState::fallback(Some("/canonical"))),
            }],
            ..AppSessionState::default()
        };
        fs::write(
            &canonical_path,
            serde_json::to_string_pretty(&canonical).expect("canonical json"),
        )
        .expect("write canonical");
        fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&vec![LegacySavedWorkspace {
                name: "legacy".to_string(),
                favorite: false,
                cwd: Some("/legacy".to_string()),
                folder_path: None,
            }])
            .expect("legacy json"),
        )
        .expect("write legacy");

        let loaded = load_session_from_dir(dir.path());
        assert_eq!(loaded.source, SessionLoadSource::Canonical);
        assert_eq!(loaded.state.workspaces[0].name, "canonical");
    }

    #[test]
    fn load_migrates_legacy_workspaces_when_canonical_missing() {
        let dir = tempdir().expect("tempdir");
        let legacy_path = legacy_workspaces_path_in(dir.path());
        fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&vec![LegacySavedWorkspace {
                name: "legacy".to_string(),
                favorite: true,
                cwd: Some("/tmp/project".to_string()),
                folder_path: None,
            }])
            .expect("legacy json"),
        )
        .expect("write legacy");

        let loaded = load_session_from_dir(dir.path());
        assert_eq!(loaded.source, SessionLoadSource::Legacy);
        assert_eq!(loaded.state.workspaces.len(), 1);
        assert_eq!(loaded.state.workspaces[0].name, "legacy");
        let LayoutNodeState::Pane(pane) = &loaded.state.workspaces[0].layout else {
            panic!("legacy migration should create a pane layout");
        };
        assert_eq!(pane.tabs.len(), 1);
        match &pane.tabs[0].content {
            TabContentState::Terminal { cwd, .. } => {
                assert_eq!(cwd.as_deref(), Some("/tmp/project"));
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn load_returns_empty_state_for_corrupt_canonical_file() {
        let dir = tempdir().expect("tempdir");
        let canonical_path = canonical_session_path_in(dir.path());
        fs::write(&canonical_path, "{not-json").expect("write corrupt canonical");

        let loaded = load_session_from_dir(dir.path());
        assert_eq!(loaded.source, SessionLoadSource::Canonical);
        assert_eq!(loaded.state, AppSessionState::default());
    }

    #[test]
    fn load_defaults_top_bar_visible_when_omitted_from_session_json() {
        let dir = tempdir().expect("tempdir");
        let canonical_path = canonical_session_path_in(dir.path());
        fs::write(
            &canonical_path,
            r#"{
                "version": 1,
                "active_workspace_index": 0,
                "sidebar": {
                    "visible": true,
                    "width": 220
                },
                "workspaces": []
            }"#,
        )
        .expect("write canonical");

        let loaded = load_session_from_dir(dir.path());
        assert!(loaded.state.top_bar_visible);
    }

    #[test]
    fn save_session_atomic_writes_canonical_file() {
        let dir = tempdir().expect("tempdir");
        let canonical_path = canonical_session_path_in(dir.path());
        let temp_path = temp_session_path(&canonical_path);
        fs::write(&temp_path, "stale session").expect("write stale session");
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o644))
            .expect("set stale session permissions");
        let mut stale_reader = fs::File::open(&temp_path).expect("open stale session");
        let state = AppSessionState {
            workspaces: vec![WorkspaceState {
                id: Some("22222222-2222-4222-8222-222222222222".to_string()),
                name: "workspace".to_string(),
                favorite: false,
                cwd: Some("/tmp".to_string()),
                folder_path: Some("/tmp".to_string()),
                autostart_command: Some("ssh user@server".to_string()),
                color: None,
                group_id: None,
                layout: LayoutNodeState::Pane(PaneState::fallback(Some("/tmp"))),
            }],
            ..AppSessionState::default()
        };

        let path = save_session_atomic_in(dir.path(), &state).expect("save canonical session");
        assert_eq!(path, canonical_path);
        assert_eq!(
            fs::metadata(&path)
                .expect("session metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let mut stale_contents = String::new();
        stale_reader
            .read_to_string(&mut stale_contents)
            .expect("read stale session inode");
        assert_eq!(stale_contents, "stale session");
        let raw = fs::read_to_string(path).expect("read canonical session");
        let decoded: AppSessionState =
            serde_json::from_str(&raw).expect("decode canonical session");
        assert_eq!(decoded.version, SESSION_VERSION);
        assert_eq!(
            decoded.workspaces[0].id.as_deref(),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert_eq!(decoded.workspaces[0].name, "workspace");
        assert_eq!(
            decoded.workspaces[0].autostart_command.as_deref(),
            Some("ssh user@server")
        );
    }

    #[test]
    fn workspace_color_round_trips_and_tolerates_missing_or_unknown_names() {
        let mut workspace = WorkspaceState {
            id: None,
            name: "colored".to_string(),
            favorite: false,
            cwd: None,
            folder_path: None,
            autostart_command: None,
            color: Some(WorkspaceColor::Teal),
            group_id: None,
            layout: LayoutNodeState::Pane(PaneState::fallback(None)),
        };

        let mut encoded = serde_json::to_value(&workspace).expect("encode workspace");
        assert_eq!(encoded["color"], "teal");
        let decoded: WorkspaceState =
            serde_json::from_value(encoded.clone()).expect("decode colored workspace");
        assert_eq!(decoded, workspace);

        // A colour this build does not know must not fail the whole session.
        encoded["color"] = serde_json::json!("chartreuse");
        let decoded: WorkspaceState =
            serde_json::from_value(encoded.clone()).expect("decode unknown color");
        assert_eq!(decoded.color, None);

        workspace.color = None;
        let encoded = serde_json::to_value(&workspace).expect("encode plain workspace");
        assert!(encoded.get("color").is_none());
        let decoded: WorkspaceState =
            serde_json::from_value(encoded).expect("decode workspace without color");
        assert_eq!(decoded.color, None);
    }

    #[test]
    fn workspace_groups_round_trip_and_are_optional() {
        let mut workspace = WorkspaceState {
            id: Some("ws".to_string()),
            name: "grouped".to_string(),
            favorite: false,
            cwd: None,
            folder_path: None,
            autostart_command: None,
            color: None,
            group_id: Some("g".to_string()),
            layout: LayoutNodeState::Pane(PaneState::fallback(None)),
        };
        let state = AppSessionState {
            workspaces: vec![workspace.clone()],
            groups: vec![WorkspaceGroupState {
                id: "g".to_string(),
                name: "Backend".to_string(),
                color: Some(WorkspaceColor::Blue),
                collapsed: true,
                position: 0,
            }],
            ..AppSessionState::default()
        };
        let encoded = serde_json::to_value(&state).expect("encode grouped session");
        assert_eq!(encoded["groups"][0]["color"], "blue");
        assert_eq!(encoded["workspaces"][0]["group_id"], "g");
        let decoded: AppSessionState =
            serde_json::from_value(encoded).expect("decode grouped session");
        assert_eq!(decoded, state);

        // Sessions without groups neither write nor need the fields.
        workspace.group_id = None;
        let plain = AppSessionState {
            workspaces: vec![workspace],
            ..AppSessionState::default()
        };
        let encoded = serde_json::to_value(&plain).expect("encode plain session");
        assert!(encoded.get("groups").is_none());
        assert!(encoded["workspaces"][0].get("group_id").is_none());

        // An unknown group colour still loads; the sidebar picks a new one.
        let raw = r#"{"groups": [{"id": "g", "name": "G", "color": "chartreuse"}]}"#;
        let decoded: AppSessionState = serde_json::from_str(raw).expect("decode unknown color");
        assert_eq!(decoded.groups[0].color, None);
        assert!(!decoded.groups[0].collapsed);
    }

    #[test]
    fn workspace_id_defaults_for_legacy_session_json() {
        let raw = r#"{
            "version": 1,
            "workspaces": [{
                "name": "legacy-shape",
                "favorite": false,
                "layout": {
                    "kind": "pane",
                    "active_tab_id": "terminal-0",
                    "tabs": [{
                        "id": "terminal-0",
                        "tab_kind": "terminal",
                        "cwd": "/tmp/project"
                    }]
                }
            }]
        }"#;

        let decoded: AppSessionState = serde_json::from_str(raw).expect("decode legacy shape");
        assert_eq!(decoded.workspaces[0].id, None);
    }

    #[test]
    fn hook_index_attaches_agent_to_matching_workspace_surface() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "workspace-a",
                        "surface_id": "42:tab-a",
                        "cwd": "/tmp/project",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: Some(42),
            active_tab_id: Some("tab-a".to_string()),
            tabs: vec![TabState::terminal("tab-a", Some("/tmp/project"))],
        });

        attach_restorable_agents_to_layout(&mut layout, "workspace-a", &index);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        match &pane.tabs[0].content {
            TabContentState::Terminal { agent, .. } => {
                let agent = agent.as_ref().expect("agent metadata");
                assert_eq!(agent.kind, RestorableAgentKind::Codex);
                assert_eq!(agent.session_id, "session-a");
                let command = agent.resume_command().expect("resume command");
                assert!(command.contains("cd '/tmp/project'; then 'codex' 'resume' 'session-a'"));
                assert!(command.contains("hooks codex cleanup"));
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn hook_index_falls_back_to_surface_when_workspace_id_drifted() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "old-workspace",
                        "surface_id": "42:tab-a",
                        "cwd": "/tmp/project",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());

        let agent = index
            .agent_for_surface("new-workspace", Some(42), "tab-a")
            .expect("agent by surface fallback");
        assert_eq!(agent.kind, RestorableAgentKind::Codex);
        assert_eq!(agent.session_id, "session-a");
    }

    #[test]
    fn hook_index_does_not_fall_back_to_ambiguous_surface() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "workspace-a",
                        "surface_id": "29:terminal-0",
                        "cwd": "/tmp/project-a",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project-a",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    },
                    "session-b": {
                        "session_id": "session-b",
                        "workspace_id": "workspace-b",
                        "surface_id": "29:terminal-0",
                        "cwd": "/tmp/project-b",
                        "pid": 2,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project-b",
                            "environment": {},
                            "captured_at": 11.0
                        },
                        "updated_at": 11.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());

        assert!(
            index
                .agent_for_surface("workspace-c", Some(29), "terminal-0")
                .is_none(),
            "duplicate surfaces across workspaces must not pick an unrelated latest session"
        );
        let exact_agent = index
            .agent_for_surface("workspace-a", Some(29), "terminal-0")
            .expect("exact workspace/surface match");
        assert_eq!(exact_agent.session_id, "session-a");
    }

    #[test]
    fn hook_index_falls_back_to_tab_id_when_pane_id_is_missing() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "old-workspace",
                        "surface_id": "42:tab-a",
                        "cwd": "/tmp/project",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());

        let agent = index
            .agent_for_surface("new-workspace", None, "tab-a")
            .expect("agent by tab id fallback");
        assert_eq!(agent.kind, RestorableAgentKind::Codex);
        assert_eq!(agent.session_id, "session-a");
    }

    #[test]
    fn hook_index_does_not_fall_back_to_ambiguous_tab_id() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "workspace-a",
                        "surface_id": "42:terminal-0",
                        "cwd": "/tmp/project-a",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project-a",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    },
                    "session-b": {
                        "session_id": "session-b",
                        "workspace_id": "workspace-b",
                        "surface_id": "99:terminal-0",
                        "cwd": "/tmp/project-b",
                        "pid": 2,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project-b",
                            "environment": {},
                            "captured_at": 11.0
                        },
                        "updated_at": 11.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());

        assert!(
            index
                .agent_for_surface("workspace-c", None, "terminal-0")
                .is_none(),
            "duplicate tab ids must not pick an unrelated latest session"
        );
        let exact_agent = index
            .agent_for_surface("workspace-a", Some(42), "terminal-0")
            .expect("exact surface match");
        assert_eq!(exact_agent.session_id, "session-a");
    }

    #[test]
    fn hook_index_uses_the_newest_session_of_a_moved_tab() {
        let dir = tempdir().expect("tempdir");
        let record = |session_id: &str, updated_at: f64| {
            serde_json::json!({
                "session_id": session_id,
                "workspace_id": "workspace-a",
                "surface_id": "42:tab-a",
                "updated_at": updated_at
            })
        };
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            serde_json::json!({
                "version": 1,
                "sessions": {
                    "a-earlier": record("a-earlier", 10.0),
                    "b-newest": record("b-newest", 11.0)
                }
            })
            .to_string(),
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());

        for (workspace_id, pane_id) in [
            ("workspace-a", Some(42)),
            ("workspace-a", Some(7)),
            ("workspace-b", Some(42)),
        ] {
            let agent = index
                .agent_for_surface(workspace_id, pane_id, "tab-a")
                .expect("agent of the moved tab");
            assert_eq!(agent.session_id, "b-newest");
        }
    }

    #[test]
    fn hook_merge_preserves_persisted_agent_when_index_misses() {
        let index = RestorableAgentIndex::default();
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: Some(42),
            active_tab_id: Some("tab-a".to_string()),
            tabs: vec![TabState {
                id: "tab-a".to_string(),
                custom_name: None,
                pinned: false,
                content: TabContentState::Terminal {
                    ssh: None,
                    cwd: Some("/tmp/project".to_string()),
                    agent: Some(RestorableAgentState {
                        kind: RestorableAgentKind::Codex,
                        session_id: "persisted-session".to_string(),
                        cwd: Some("/tmp/project".to_string()),
                        launch_command: None,
                        restore_on_startup: true,
                    }),
                },
            }],
        });

        attach_restorable_agents_to_layout(&mut layout, "workspace-a", &index);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        match &pane.tabs[0].content {
            TabContentState::Terminal { agent, .. } => {
                assert_eq!(
                    agent.as_ref().map(|agent| agent.session_id.as_str()),
                    Some("persisted-session")
                );
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn pending_sweep_skips_older_sessions_of_other_agents_in_that_tab() {
        let dir = tempdir().unwrap();
        let record = |session_id: &str, surface_id: &str, updated_at: f64| {
            serde_json::json!({
                "session_id": session_id, "workspace_id": "ws",
                "surface_id": surface_id, "updated_at": updated_at
            })
        };
        fs::write(
            dir.path().join("claude-hook-sessions.json"),
            serde_json::json!({
                "version": 1,
                "sessions": {},
                "pending_sweeps": [{"tab": "tab-a", "up_to": 20.0}]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            serde_json::json!({
                "version": 1,
                "sessions": {
                    "older": record("older", "1:tab-a", 10.0),
                    "newer": record("newer", "2:tab-b", 10.0),
                    "resumed": record("resumed", "3:tab-c", 30.0)
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join("gemini-hook-sessions.json"),
            serde_json::json!({
                "version": 1,
                "sessions": {"later": record("later", "4:tab-a", 30.0)}
            })
            .to_string(),
        )
        .unwrap();

        let index = RestorableAgentIndex::load_from_dir(dir.path());
        let session = |pane: u32, tab: &str| {
            index
                .agent_for_surface("ws", Some(pane), tab)
                .map(|agent| agent.session_id)
        };
        // Without the sweep, pane 1 would restore "older"; the tab now
        // resolves to the session that started there after the sweep.
        assert_eq!(session(1, "tab-a").as_deref(), Some("later"));
        assert_eq!(session(2, "tab-b").as_deref(), Some("newer"));
        assert_eq!(session(3, "tab-c").as_deref(), Some("resumed"));
        assert_eq!(session(4, "tab-a").as_deref(), Some("later"));
    }

    #[test]
    fn hook_cleanup_clears_cached_binding_after_pane_and_workspace_move() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            serde_json::json!({
                "version": 1,
                "sessions": {},
                "ended_sessions": [{
                    "session_id": "ended", "workspace_id": "old-workspace",
                    "surface_id": "42:tab-a", "updated_at": 20.0
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mut tab = TabState::terminal("tab-a", None);
        let TabContentState::Terminal { agent, .. } = &mut tab.content else {
            unreachable!()
        };
        *agent = Some(RestorableAgentState {
            kind: RestorableAgentKind::Codex,
            session_id: "ended".into(),
            cwd: None,
            launch_command: None,
            restore_on_startup: true,
        });
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: Some(99),
            active_tab_id: Some("tab-a".into()),
            tabs: vec![tab],
        });
        let index = RestorableAgentIndex::load_from_dir(dir.path());
        attach_restorable_agents_to_layout(&mut layout, "new-workspace", &index);
        let LayoutNodeState::Pane(pane) = layout else {
            unreachable!()
        };
        let TabContentState::Terminal { agent, .. } = &pane.tabs[0].content else {
            unreachable!()
        };
        assert!(
            agent.is_none(),
            "explicit cleanup must prevent the cached agent from resuming again"
        );
    }

    #[test]
    fn hook_cleanup_does_not_clear_another_kind_session_or_tab() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            serde_json::json!({
                "version": 1, "sessions": {}, "ended_sessions": [{
                    "session_id": "ended", "workspace_id": "workspace",
                    "surface_id": "42:tab-a", "updated_at": 20.0
                }]
            })
            .to_string(),
        )
        .unwrap();
        let index = RestorableAgentIndex::load_from_dir(dir.path());
        for (kind, session_id, tab_id) in [
            (RestorableAgentKind::Claude, "ended", "tab-a"),
            (RestorableAgentKind::Codex, "new-session", "tab-a"),
            (RestorableAgentKind::Codex, "ended", "tab-b"),
        ] {
            let binding = RestorableAgentState {
                kind,
                session_id: session_id.into(),
                cwd: None,
                launch_command: None,
                restore_on_startup: true,
            };
            let mut tab = TabState::terminal(tab_id, None);
            let TabContentState::Terminal { agent, .. } = &mut tab.content else {
                unreachable!()
            };
            *agent = Some(binding.clone());
            let mut layout = LayoutNodeState::Pane(PaneState {
                pane_id: Some(42),
                active_tab_id: Some(tab_id.into()),
                tabs: vec![tab],
            });
            attach_restorable_agents_to_layout(&mut layout, "workspace", &index);
            let LayoutNodeState::Pane(pane) = layout else {
                unreachable!()
            };
            let TabContentState::Terminal { agent, .. } = &pane.tabs[0].content else {
                unreachable!()
            };
            assert_eq!(agent.as_ref(), Some(&binding));
        }
    }

    #[test]
    fn hook_merge_recovers_agent_without_workspace_or_pane_id() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "old-workspace",
                        "surface_id": "42:tab-a",
                        "cwd": "/tmp/project",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: None,
            active_tab_id: Some("tab-a".to_string()),
            tabs: vec![TabState::terminal("tab-a", Some("/tmp/project"))],
        });

        attach_restorable_agents_to_layout(&mut layout, "", &index);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        match &pane.tabs[0].content {
            TabContentState::Terminal { agent, .. } => {
                assert_eq!(
                    agent.as_ref().map(|agent| agent.session_id.as_str()),
                    Some("session-a")
                );
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn terminal_tab_state_round_trips_restorable_agent_metadata() {
        let tab = TabState {
            id: "tab-a".to_string(),
            custom_name: None,
            pinned: false,
            content: TabContentState::Terminal {
                ssh: None,
                cwd: Some("/tmp/project".to_string()),
                agent: Some(RestorableAgentState {
                    kind: RestorableAgentKind::Codex,
                    session_id: "sess-123".to_string(),
                    cwd: Some("/tmp/project".to_string()),
                    launch_command: Some(AgentLaunchCommandState {
                        executable: "codex".to_string(),
                        arguments: vec![
                            "codex".to_string(),
                            "--model".to_string(),
                            "gpt-5.5".to_string(),
                        ],
                        cwd: Some("/tmp/project".to_string()),
                        environment: Default::default(),
                        captured_at: Some(12.0),
                    }),
                    restore_on_startup: true,
                }),
            },
        };

        let raw = serde_json::to_string(&tab).expect("encode tab");
        let decoded: TabState = serde_json::from_str(&raw).expect("decode tab");

        match decoded.content {
            TabContentState::Terminal { agent, .. } => {
                let agent = agent.expect("agent metadata");
                assert_eq!(agent.kind, RestorableAgentKind::Codex);
                assert_eq!(agent.session_id, "sess-123");
                assert_eq!(
                    agent
                        .launch_command
                        .expect("launch command")
                        .arguments
                        .as_slice(),
                    ["codex", "--model", "gpt-5.5"]
                );
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn restorable_agent_resume_command_runs_from_cwd() {
        let agent = RestorableAgentState {
            kind: RestorableAgentKind::Codex,
            session_id: "sess-123".to_string(),
            cwd: Some("/tmp/project".to_string()),
            launch_command: Some(AgentLaunchCommandState {
                executable: "codex".to_string(),
                arguments: vec!["codex".to_string()],
                cwd: Some("/tmp/project".to_string()),
                environment: Default::default(),
                captured_at: Some(12.0),
            }),
            restore_on_startup: true,
        };

        let command = agent.resume_command().expect("resume command");
        assert!(command.contains("cd '/tmp/project'; then 'codex' 'resume' 'sess-123'"));
        assert!(command.contains("hooks codex cleanup"));
        assert!(command.contains("exec \"${SHELL:-/bin/sh}\" -l"));
    }

    #[test]
    fn restored_agent_forgets_its_session_only_after_it_ran() {
        let dir = tempdir().expect("tempdir");
        let forgotten = dir.path().join("forgotten");
        let cli = dir.path().join("cli");
        fs::write(&cli, format!("#!/bin/sh\n: > '{}'\n", forgotten.display())).expect("stub cli");
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).expect("stub mode");
        let missing = dir.path().join("missing").to_string_lossy().into_owned();
        let present = dir.path().to_string_lossy().into_owned();

        for (cwd, agent, forgets) in [
            (Some(missing.as_str()), "true", false),
            (Some(present.as_str()), missing.as_str(), false),
            (None, missing.as_str(), false),
            (Some(present.as_str()), "true", true),
            (None, "false", true),
        ] {
            let command =
                wrap_restored_agent_command(RestorableAgentKind::Codex, "sess", cwd, agent)
                    .replace(&limux_cli_executable(), &cli.to_string_lossy());
            let status = std::process::Command::new("/bin/sh")
                .args(["-c", &command])
                .env("SHELL", "true")
                .status()
                .expect("run restored agent");
            assert!(status.success(), "{command}");
            assert_eq!(forgotten.exists(), forgets, "{command}");
        }
    }

    #[test]
    fn legacy_restorable_agent_without_restore_marker_does_not_resume() {
        let agent = RestorableAgentState {
            kind: RestorableAgentKind::Codex,
            session_id: "old-stale-session".to_string(),
            cwd: Some("/tmp/project".to_string()),
            launch_command: None,
            restore_on_startup: false,
        };

        assert_eq!(agent.resume_command(), None);
    }

    #[test]
    fn normalize_layout_falls_back_to_first_tab_when_active_tab_is_stale() {
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: None,
            active_tab_id: Some("missing".to_string()),
            tabs: vec![TabState {
                id: "browser-1".to_string(),
                custom_name: None,
                pinned: false,
                content: TabContentState::Browser {
                    uri: Some("https://example.com".to_string()),
                },
            }],
        });

        normalize_layout(&mut layout, None);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        assert_eq!(pane.active_tab_id.as_deref(), Some("browser-1"));
    }

    #[test]
    fn normalize_layout_rebuilds_empty_pane_from_working_directory() {
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: None,
            active_tab_id: None,
            tabs: Vec::new(),
        });

        normalize_layout(&mut layout, Some("/tmp/project"));

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        assert_eq!(pane.tabs.len(), 1);
        match &pane.tabs[0].content {
            TabContentState::Terminal { cwd, .. } => {
                assert_eq!(cwd.as_deref(), Some("/tmp/project"));
            }
            other => panic!("expected terminal fallback, got {other:?}"),
        }
    }

    #[test]
    fn default_panes_get_unique_tab_ids() {
        // A workspace's first tab can be moved into another workspace's pane
        // (issue #201), so default tab ids must not collide across panes.
        let ids = [
            PaneState::fallback(None).tabs[0].id.clone(),
            PaneState::fallback(None).tabs[0].id.clone(),
            PaneState::browser_only(None).tabs[0].id.clone(),
            PaneState::browser_only(None).tabs[0].id.clone(),
        ]
        .into_iter()
        .chain(
            AppSessionState::from_legacy(vec![
                LegacySavedWorkspace {
                    name: "a".into(),
                    favorite: false,
                    cwd: None,
                    folder_path: None,
                },
                LegacySavedWorkspace {
                    name: "b".into(),
                    favorite: false,
                    cwd: None,
                    folder_path: None,
                },
            ])
            .workspaces
            .into_iter()
            .map(|workspace| match workspace.layout {
                LayoutNodeState::Pane(pane) => pane.tabs[0].id.clone(),
                LayoutNodeState::Split(_) => panic!("legacy workspace must be a single pane"),
            }),
        )
        .collect::<Vec<_>>();
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(
            unique.len(),
            ids.len(),
            "duplicate default tab ids: {ids:?}"
        );
    }

    #[test]
    fn browser_only_pane_creates_a_single_browser_tab() {
        let pane = PaneState::browser_only(Some("https://example.com"));

        assert_eq!(pane.tabs.len(), 1);
        assert_eq!(
            pane.active_tab_id.as_deref(),
            Some(pane.tabs[0].id.as_str())
        );
        match &pane.tabs[0].content {
            TabContentState::Browser { uri } => {
                assert_eq!(uri.as_deref(), Some("https://example.com"));
            }
            other => panic!("expected browser tab, got {other:?}"),
        }
    }

    #[test]
    fn keybind_tab_round_trips_through_session_json() {
        let state = AppSessionState {
            top_bar_visible: false,
            workspaces: vec![WorkspaceState {
                id: Some("33333333-3333-4333-8333-333333333333".to_string()),
                name: "workspace".to_string(),
                favorite: false,
                cwd: None,
                folder_path: None,
                autostart_command: None,
                color: None,
                group_id: None,
                layout: LayoutNodeState::Pane(PaneState {
                    pane_id: None,
                    active_tab_id: Some("keybinds-1".to_string()),
                    tabs: vec![TabState {
                        id: "keybinds-1".to_string(),
                        custom_name: None,
                        pinned: false,
                        content: TabContentState::Keybinds {},
                    }],
                }),
            }],
            ..AppSessionState::default()
        };

        let raw = serde_json::to_string(&state).expect("serialize session");
        let decoded: AppSessionState = serde_json::from_str(&raw).expect("deserialize session");

        assert!(!decoded.top_bar_visible);
        let LayoutNodeState::Pane(pane) = &decoded.workspaces[0].layout else {
            panic!("expected pane");
        };
        assert_eq!(pane.active_tab_id.as_deref(), Some("keybinds-1"));
        assert!(matches!(pane.tabs[0].content, TabContentState::Keybinds {}));
    }

    #[test]
    fn split_ratio_helpers_clamp_invalid_values() {
        assert_eq!(clamp_split_ratio(f64::NAN), DEFAULT_SPLIT_RATIO);
        assert_eq!(split_ratio_from_position(0, 0), DEFAULT_SPLIT_RATIO);
        assert!(split_ratio_from_position(9999, 10) <= MAX_SPLIT_RATIO);
        assert_eq!(split_position_from_ratio(f64::INFINITY, 200), 100);
    }

    #[test]
    fn clamp_split_position_keeps_both_children_at_their_minimum() {
        // Restored 0.1085 ratio on an 869 px split: 94 px < 160 px minimum.
        assert_eq!(clamp_split_position(94, 160, 160, 868), 160);
        assert_eq!(clamp_split_position(800, 160, 160, 868), 708);
        assert_eq!(clamp_split_position(434, 160, 160, 868), 434);
        // Too small for both minimums: leave the position alone.
        assert_eq!(clamp_split_position(94, 160, 160, 300), 94);
    }

    #[test]
    fn nested_split_min_extent_sums_along_and_maxes_across() {
        assert_eq!(nested_split_min_extent(160, 320, true, 1), 481);
        assert_eq!(nested_split_min_extent(160, 320, false, 1), 320);
    }

    #[test]
    fn snapshot_split_ratio_preserves_stored_ratio_when_unallocated() {
        assert_eq!(snapshot_split_ratio(0, 0, Some(0.73)), 0.73);
        assert_eq!(
            snapshot_split_ratio(0, 0, Some(f64::INFINITY)),
            DEFAULT_SPLIT_RATIO
        );
        assert_eq!(snapshot_split_ratio(0, 0, None), DEFAULT_SPLIT_RATIO);
    }

    #[test]
    fn restorable_agent_resume_preserves_config_dir_flags_and_allowed_environment() {
        let mut environment = BTreeMap::new();
        environment.insert(
            "GEMINI_CLI_HOME".to_string(),
            "/tmp/gemini-home".to_string(),
        );
        environment.insert(
            "GEMINI_CONFIG_DIR".to_string(),
            "/tmp/ignored-gemini-cfg".to_string(),
        );
        let agent = RestorableAgentState {
            kind: RestorableAgentKind::Gemini,
            session_id: "gem-sess-1".to_string(),
            cwd: Some("/tmp/project".to_string()),
            launch_command: Some(AgentLaunchCommandState {
                executable: "gemini".to_string(),
                arguments: vec![
                    "gemini".to_string(),
                    "--sandbox".to_string(),
                    "--config-dir".to_string(),
                    "/tmp/gemini-work".to_string(),
                    "--yolo".to_string(),
                    "--model".to_string(),
                    "gemini-2.5-pro".to_string(),
                ],
                cwd: Some("/tmp/project".to_string()),
                environment,
                captured_at: Some(15.0),
            }),
            restore_on_startup: true,
        };

        let command = agent.resume_command().expect("resume command");
        assert!(command.contains(
            "cd '/tmp/project'; then 'env' 'GEMINI_CLI_HOME=/tmp/gemini-home' 'gemini' '--resume' 'gem-sess-1' '--sandbox' '--config-dir' '/tmp/gemini-work' '--yolo' '--model' 'gemini-2.5-pro'"
        ));
        assert!(!command.contains("GEMINI_CONFIG_DIR"));
        assert!(command.contains("hooks gemini cleanup"));
    }

    #[test]
    fn hook_index_loads_agy_sessions_and_resumes_conversation() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("agy-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "conv-99": {
                        "session_id": "conv-99",
                        "workspace_id": "ws-1",
                        "surface_id": "7:tab-agy",
                        "cwd": "/tmp/agy-repo",
                        "pid": 100,
                        "launch_command": {
                            "executable": "agy",
                            "arguments": ["agy", "--sandbox", "--model", "gemini-2.5-pro"],
                            "cwd": "/tmp/agy-repo",
                            "environment": {"AGY_CONFIG_DIR": "/tmp/agy-cfg"},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write agy hook state");

        let index = RestorableAgentIndex::load_from_dir(dir.path());
        let agent = index
            .agent_for_surface("ws-1", Some(7), "tab-agy")
            .expect("agy restorable state");
        assert_eq!(agent.kind, RestorableAgentKind::Agy);
        let command = agent.resume_command().expect("agy resume command");
        assert!(command.contains(
            "cd '/tmp/agy-repo'; then 'agy' '--conversation' 'conv-99' '--sandbox' '--model' 'gemini-2.5-pro'"
        ));
        assert!(!command.contains("AGY_CONFIG_DIR"));
        assert!(command.contains("hooks agy cleanup"));
    }

    #[test]
    fn cached_ended_agent_bindings_track_cleanup_and_clear_on_resume() {
        let _lock = ENDED_CACHE_TEST_LOCK.lock().expect("ended cache test lock");
        let dir = tempdir().expect("tempdir");
        let tab_id = new_tab_id();
        let surface_id = format!("4:{tab_id}");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            serde_json::json!({
                "version": 1,
                "sessions": {},
                "ended_sessions": [{
                    "session_id": "sess-cache-1",
                    "workspace_id": "ws-1",
                    "surface_id": surface_id,
                    "updated_at": 10.0
                }]
            })
            .to_string(),
        )
        .expect("write ended codex state");

        let ended_index = RestorableAgentIndex::load_from_dir(dir.path());
        sync_cached_ended_agent_bindings(&ended_index);
        assert!(is_cached_ended_agent_binding(
            RestorableAgentKind::Codex,
            "sess-cache-1",
            &tab_id
        ));

        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            serde_json::json!({
                "version": 1,
                "sessions": {
                    "sess-cache-1": {
                        "session_id": "sess-cache-1",
                        "workspace_id": "ws-1",
                        "surface_id": surface_id,
                        "updated_at": 20.0
                    }
                }
            })
            .to_string(),
        )
        .expect("write resumed codex state");

        let resumed_index = RestorableAgentIndex::load_from_dir(dir.path());
        sync_cached_ended_agent_bindings(&resumed_index);
        assert!(!is_cached_ended_agent_binding(
            RestorableAgentKind::Codex,
            "sess-cache-1",
            &tab_id
        ));
    }

    #[test]
    fn sync_cached_ended_agent_bindings_clears_entries_removed_after_pruning_or_dir_switch() {
        let _lock = ENDED_CACHE_TEST_LOCK.lock().expect("ended cache test lock");
        let dir_a = tempdir().expect("tempdir a");
        let dir_b = tempdir().expect("tempdir b");
        let tab_id = new_tab_id();
        let surface_id = format!("4:{tab_id}");
        fs::write(
            dir_a.path().join("codex-hook-sessions.json"),
            serde_json::json!({
                "version": 1,
                "sessions": {},
                "ended_sessions": [{
                    "session_id": "sess-pruned-1",
                    "workspace_id": "ws-1",
                    "surface_id": surface_id,
                    "updated_at": 10.0
                }]
            })
            .to_string(),
        )
        .expect("write ended codex state in dir_a");

        let index_a = RestorableAgentIndex::load_from_dir(dir_a.path());
        sync_cached_ended_agent_bindings(&index_a);
        assert!(is_cached_ended_agent_binding(
            RestorableAgentKind::Codex,
            "sess-pruned-1",
            &tab_id
        ));

        let index_b = RestorableAgentIndex::load_from_dir(dir_b.path());
        sync_cached_ended_agent_bindings(&index_b);
        assert!(!is_cached_ended_agent_binding(
            RestorableAgentKind::Codex,
            "sess-pruned-1",
            &tab_id
        ));
    }
}
