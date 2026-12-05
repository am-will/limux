use anyhow::{bail, Context, Result};
#[cfg(test)]
pub(crate) use limux_control::agent_sessions::build_resume_command;
pub(crate) use limux_control::agent_sessions::{
    filter_allowed_environment, normalize_captured_process_args, sanitize_launch_arguments,
    AgentKind, AgentLaunchCommand as AgentLaunchCommandRecord,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STORE_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const STORE_LOCK_RETRY: Duration = Duration::from_millis(10);
const MAX_ENDED_SESSIONS: usize = 256;
const ENDED_SESSION_RETENTION_SECS: f64 = 30.0 * 86_400.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct AgentHookSessionRecord {
    pub(crate) session_id: String,
    pub(crate) workspace_id: String,
    pub(crate) surface_id: String,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) pid: Option<u32>,
    #[serde(default)]
    pub(crate) launch_command: Option<AgentLaunchCommandRecord>,
    pub(crate) updated_at: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AgentHookSessionFile {
    version: u32,
    #[serde(default)]
    sessions: BTreeMap<String, AgentHookSessionRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ended_sessions: Vec<EndedAgentHookSession>,
}

/// Ends the sessions a terminal ran before one that ended: the same tab, last
/// seen no later than `up_to`, unless another process still runs them.
#[derive(Clone, Debug, PartialEq)]
struct ReplacedSessionsSweep {
    tab: String,
    up_to: f64,
    /// The process of the session that ended: its older sessions end even
    /// though it is still running while its `SessionEnd` hook runs.
    pid: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EndedAgentHookSession {
    session_id: String,
    workspace_id: String,
    surface_id: String,
    updated_at: f64,
    /// The user quit this session (/exit, /logout): only a new `SessionStart`
    /// of it brings it back, not a late hook or a process snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    user_exit: bool,
    /// The agent process the session last ran in, if known: a snapshot of that
    /// same process can't bring the session back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
}

/// What `upsert_snapshot` did with a session it found running.
#[derive(Debug, PartialEq)]
pub(crate) enum SnapshotOutcome {
    /// Ended in that terminal; not recorded.
    Skipped,
    /// Recorded, replacing these sessions of the same terminal.
    Recorded(Vec<String>),
}

pub(crate) struct AgentHookSessionStore {
    path: PathBuf,
    session_dir: PathBuf,
}

impl AgentHookSessionStore {
    pub(crate) fn new(agent: AgentKind) -> Self {
        Self::new_for_agent_name(agent.store_name())
    }

    pub(crate) fn new_for_agent_name(agent: &str) -> Self {
        let filename = format!("{}-hook-sessions.json", safe_store_name(agent));
        let session_dir = session_persistence_dir();
        if let Some(dir) =
            std::env::var_os("LIMUX_AGENT_HOOK_STATE_DIR").filter(|value| !value.is_empty())
        {
            let dir = PathBuf::from(dir);
            return Self {
                path: dir.join(filename),
                session_dir,
            };
        }
        Self {
            path: state_dir().join(filename),
            session_dir,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_dir(agent: &str, dir: &Path) -> Self {
        Self {
            path: dir.join(format!("{}-hook-sessions.json", safe_store_name(agent))),
            session_dir: dir.to_path_buf(),
        }
    }

    #[cfg(test)]
    fn lookup(&self, session_id: &str) -> Result<Option<AgentHookSessionRecord>> {
        let session_id = normalized(session_id);
        if session_id.is_none() {
            return Ok(None);
        }
        let file = self.load()?;
        Ok(file.sessions.get(session_id.as_deref().unwrap()).cloned())
    }

    pub(crate) fn session_for_live_pid(
        &self,
        pid: u32,
        workspace_id: &str,
        surface_id: &str,
    ) -> Result<Option<String>> {
        let file = self.load()?;
        let target_tab = tab_identity(surface_id);
        let best = file
            .sessions
            .values()
            .filter(|record| {
                record.pid == Some(pid)
                    && record.workspace_id == workspace_id
                    && (record.surface_id == surface_id
                        || (!target_tab.is_empty()
                            && tab_identity(&record.surface_id) == target_tab))
            })
            .max_by(|a, b| a.updated_at.total_cmp(&b.updated_at));
        Ok(best.map(|record| record.session_id.clone()))
    }

    /// Records a session a snapshot found running (only checks it when
    /// `dry_run`). Skipped when the user quit it in that terminal or its own
    /// process ended it there.
    pub(crate) fn upsert_snapshot(
        &self,
        mut record: AgentHookSessionRecord,
        dry_run: bool,
    ) -> Result<SnapshotOutcome> {
        let Some(session_id) = normalized(&record.session_id) else {
            return Ok(SnapshotOutcome::Recorded(Vec::new()));
        };
        record.session_id = session_id.clone();
        if dry_run {
            return Ok(
                if snapshot_is_ended(&self.load()?.ended_sessions, &record) {
                    SnapshotOutcome::Skipped
                } else {
                    SnapshotOutcome::Recorded(Vec::new())
                },
            );
        }
        let _lock = self.lock()?;
        let mut file = self.load()?;
        if snapshot_is_ended(&file.ended_sessions, &record) {
            return Ok(SnapshotOutcome::Skipped);
        }
        let now = now_seconds();
        let target_tab = tab_identity(&record.surface_id);
        let superseded: Vec<String> = file
            .sessions
            .iter()
            .filter(|(key, existing)| {
                *key != &session_id
                    && existing.workspace_id == record.workspace_id
                    && (existing.surface_id == record.surface_id
                        || (!target_tab.is_empty()
                            && tab_identity(&existing.surface_id) == target_tab))
            })
            .map(|(key, _)| key.clone())
            .collect();
        // Tombstone them, so a saved layout that still names one doesn't
        // restore it when this session ends later.
        for key in &superseded {
            if let Some(old) = file.sessions.remove(key) {
                let mut entry = ended_entry(old, now);
                entry.pid = None;
                mark_ended(&mut file.ended_sessions, entry);
            }
        }
        file.ended_sessions.retain(|ended| {
            ended.session_id != session_id
                || tab_identity(&ended.surface_id) != tab_identity(&record.surface_id)
        });
        prune_ended_sessions(&mut file.ended_sessions, now, || {
            SessionReferences::load(&self.session_dir)
        });
        file.version = 1;
        file.sessions.insert(session_id, record);
        self.save(&file)?;
        Ok(SnapshotOutcome::Recorded(superseded))
    }

    #[cfg(test)]
    pub(crate) fn update(
        &self,
        session_id: &str,
        update: impl FnOnce(Option<&AgentHookSessionRecord>) -> AgentHookSessionRecord,
    ) -> Result<()> {
        self.update_from_hook(session_id, true, update)
    }

    /// Records a hook of a running session. Only `starts_session` (its
    /// `SessionStart`) brings back a session the user quit in that terminal; a
    /// hook arriving after the quit leaves it ended.
    pub(crate) fn update_from_hook(
        &self,
        session_id: &str,
        starts_session: bool,
        update: impl FnOnce(Option<&AgentHookSessionRecord>) -> AgentHookSessionRecord,
    ) -> Result<()> {
        let Some(session_id) = normalized(session_id) else {
            return Ok(());
        };
        let _lock = self.lock()?;
        let mut file = self.load()?;
        let record = update(file.sessions.get(&session_id));
        if !starts_session && exited_by_user(&file.ended_sessions, &session_id, &record.surface_id)
        {
            return Ok(());
        }
        let ended_before = file.ended_sessions.len();
        file.ended_sessions.retain(|ended| {
            ended.session_id != session_id
                || tab_identity(&ended.surface_id) != tab_identity(&record.surface_id)
        });
        prune_ended_sessions(&mut file.ended_sessions, now_seconds(), || {
            SessionReferences::load(&self.session_dir)
        });
        let ended_changed = file.ended_sessions.len() != ended_before;
        if !ended_changed
            && file.version == 1
            && file.sessions.get(&session_id).is_some_and(|existing| {
                record_unchanged_and_newest(&file.sessions, &session_id, &record)
                    && !sibling_store_has_newer_surface_session(&self.path, existing)
            })
        {
            return Ok(());
        }
        file.version = 1;
        file.sessions.insert(session_id, record);
        self.save(&file)
    }

    #[cfg(test)]
    pub(crate) fn remove(
        &self,
        session_id: &str,
        workspace_id: Option<&str>,
        surface_id: Option<&str>,
    ) -> Result<()> {
        self.end(session_id, workspace_id, surface_id, false)
    }

    /// Ends a session (Limux cleanup, a failed restore, the user quitting): it
    /// is not restored again, with the older sessions it replaced in its
    /// terminal. `user_exit`: the user quit it, so it stays ended until it
    /// starts again (see `update_from_hook`).
    pub(crate) fn end(
        &self,
        session_id: &str,
        workspace_id: Option<&str>,
        surface_id: Option<&str>,
        user_exit: bool,
    ) -> Result<()> {
        let Some(session_id) = normalized(session_id) else {
            return Ok(());
        };
        let now = now_seconds();
        let sweep = {
            let _lock = self.lock()?;
            let mut file = self.load()?;
            // The same conversation can run in another terminal than the one
            // that ended it: leave that binding alone.
            let surface_id = surface_id.and_then(normalized);
            let elsewhere = file.sessions.get(&session_id).is_some_and(|record| {
                surface_id.as_deref().is_some_and(|surface_id| {
                    tab_identity(&record.surface_id) != tab_identity(surface_id)
                })
            });
            let removed = if elsewhere {
                None
            } else {
                file.sessions.remove(&session_id)
            };
            let surface_id = surface_id.or_else(|| {
                removed
                    .as_ref()
                    .and_then(|record| normalized(&record.surface_id))
            });
            // An older session that ran in this terminal (before /clear, a
            // crash) was replaced by this one: it ends here too, or the next
            // start would restore it in place of the one that just ended.
            let sweep = removed
                .as_ref()
                .zip(surface_id.as_deref())
                .map(|(removed, surface_id)| ReplacedSessionsSweep {
                    tab: tab_identity(surface_id).to_owned(),
                    up_to: removed.updated_at,
                    pid: removed.pid,
                });
            if let Some(sweep) = &sweep {
                end_replaced_sessions(&mut file, sweep, now);
            }
            if let Some(surface_id) = surface_id {
                mark_ended(
                    &mut file.ended_sessions,
                    EndedAgentHookSession {
                        session_id,
                        workspace_id: workspace_id
                            .and_then(normalized)
                            .or_else(|| {
                                removed
                                    .as_ref()
                                    .and_then(|record| normalized(&record.workspace_id))
                            })
                            .unwrap_or_default(),
                        surface_id,
                        updated_at: now,
                        user_exit,
                        pid: removed.as_ref().and_then(|record| record.pid),
                    },
                );
            }
            prune_ended_sessions(&mut file.ended_sessions, now, || {
                SessionReferences::load(&self.session_dir)
            });
            self.save(&file)?;
            sweep
        };
        // Restore picks the newest session of a terminal across all agents, so
        // another agent's older session there must end too. One lock at a time.
        let Some(sweep) = sweep else {
            return Ok(());
        };
        let mut first_error = None;
        for sibling in self.sibling_stores() {
            if let Err(error) = sibling.end_replaced_sessions(&sweep, now) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn end_replaced_sessions(&self, sweep: &ReplacedSessionsSweep, now: f64) -> Result<()> {
        let _lock = self.lock()?;
        let mut file = self.load()?;
        if !end_replaced_sessions(&mut file, sweep, now) {
            return Ok(());
        }
        prune_ended_sessions(&mut file.ended_sessions, now, || {
            SessionReferences::load(&self.session_dir)
        });
        self.save(&file)
    }

    /// The other agents' stores in this store's directory.
    fn sibling_stores(&self) -> Vec<Self> {
        let Some(Ok(entries)) = self.path.parent().map(fs::read_dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path != &self.path
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with("-hook-sessions.json"))
            })
            .map(|path| Self {
                path,
                session_dir: self.session_dir.clone(),
            })
            .collect()
    }

    fn lock(&self) -> Result<File> {
        if let Some(parent) = self.path.parent() {
            ensure_private_dir(parent)?;
        }
        // Keep a stable sibling inode: the JSON is replaced by rename, and
        // unlinking the lock file would let another writer lock a different inode.
        let lock_path = self.path.with_extension("lock");
        let mut opts = File::options();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        opts.mode(0o600);
        let lock = opts
            .open(&lock_path)
            .with_context(|| format!("failed to open {}", lock_path.display()))?;
        let deadline = Instant::now() + STORE_LOCK_TIMEOUT;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        bail!(
                            "timed out acquiring hook store lock {}",
                            lock_path.display()
                        );
                    }
                    std::thread::sleep(STORE_LOCK_RETRY);
                }
                Err(TryLockError::Error(error)) => {
                    return Err(error)
                        .with_context(|| format!("failed to lock {}", lock_path.display()));
                }
            }
        }
    }

    fn load(&self) -> Result<AgentHookSessionFile> {
        if !self.path.exists() {
            return Ok(AgentHookSessionFile {
                version: 1,
                sessions: BTreeMap::new(),
                ended_sessions: Vec::new(),
            });
        }
        let raw = fs::read_to_string(&self.path)
            .with_context(|| format!("failed to read {}", self.path.display()))?;
        let mut file: AgentHookSessionFile = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", self.path.display()))?;
        if file.version == 0 {
            file.version = 1;
        }
        Ok(file)
    }

    fn save(&self, file: &AgentHookSessionFile) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            ensure_private_dir(parent)?;
        }
        let temp = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        let json = serde_json::to_vec_pretty(file).context("failed to encode hook store")?;
        write_private_file(&temp, &json)?;
        fs::rename(&temp, &self.path)
            .with_context(|| format!("failed to replace {}", self.path.display()))?;
        Ok(())
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("failed to create {}", dir.display()))
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut opts = File::options();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("failed to write {}", path.display()))
}

enum SessionReferences {
    Known {
        tab_ids: BTreeSet<String>,
        session_ids: BTreeSet<String>,
    },
    Unknown,
}

impl SessionReferences {
    fn load(session_dir: &Path) -> Self {
        let entries = match fs::read_dir(session_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Self::Known {
                    tab_ids: BTreeSet::new(),
                    session_ids: BTreeSet::new(),
                };
            }
            Err(_) => return Self::Unknown,
        };

        let mut candidate_paths = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                return Self::Unknown;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name == "session.json"
                || (name.starts_with("session-recovery-") && name.ends_with(".json"))
            {
                candidate_paths.push(entry.path());
            }
        }

        let mut tab_ids = BTreeSet::new();
        let mut session_ids = BTreeSet::new();
        for path in candidate_paths {
            let raw = match fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(_) => return Self::Unknown,
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
                return Self::Unknown;
            };
            if collect_session_value_references(&value, &mut tab_ids, &mut session_ids).is_err() {
                return Self::Unknown;
            }
        }

        Self::Known {
            tab_ids,
            session_ids,
        }
    }

    fn is_referenced(&self, entry: &EndedAgentHookSession) -> bool {
        match self {
            Self::Unknown => true,
            Self::Known {
                tab_ids,
                session_ids,
            } => {
                let tab_id = tab_identity(&entry.surface_id);
                (!tab_id.is_empty() && tab_ids.contains(tab_id))
                    || session_ids.contains(entry.session_id.trim())
            }
        }
    }
}

fn collect_session_value_references(
    value: &serde_json::Value,
    tab_ids: &mut BTreeSet<String>,
    session_ids: &mut BTreeSet<String>,
) -> std::result::Result<(), ()> {
    let root = value.as_object().ok_or(())?;
    let Some(workspaces) = root.get("workspaces") else {
        return Ok(());
    };
    for workspace in workspaces.as_array().ok_or(())? {
        let workspace_obj = workspace.as_object().ok_or(())?;
        let layout = workspace_obj.get("layout").ok_or(())?;
        collect_layout_value_references(layout, tab_ids, session_ids)?;
    }
    Ok(())
}

fn collect_layout_value_references(
    layout: &serde_json::Value,
    tab_ids: &mut BTreeSet<String>,
    session_ids: &mut BTreeSet<String>,
) -> std::result::Result<(), ()> {
    let layout_obj = layout.as_object().ok_or(())?;
    match layout_obj.get("kind").and_then(serde_json::Value::as_str) {
        Some("pane") => {
            if let Some(tabs) = layout_obj.get("tabs") {
                for tab in tabs.as_array().ok_or(())? {
                    let tab_obj = tab.as_object().ok_or(())?;
                    if let Some(id) = tab_obj
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .and_then(normalized)
                    {
                        tab_ids.insert(id);
                    }
                    if let Some(agent) = tab_obj.get("agent").filter(|value| !value.is_null()) {
                        let agent_obj = agent.as_object().ok_or(())?;
                        if let Some(session_id) = agent_obj
                            .get("session_id")
                            .and_then(serde_json::Value::as_str)
                            .and_then(normalized)
                        {
                            session_ids.insert(session_id);
                        }
                    }
                }
            }
            Ok(())
        }
        Some("split") => {
            collect_layout_value_references(
                layout_obj.get("start").ok_or(())?,
                tab_ids,
                session_ids,
            )?;
            collect_layout_value_references(layout_obj.get("end").ok_or(())?, tab_ids, session_ids)
        }
        _ => Err(()),
    }
}

/// Tombstones `entry`, replacing an older tombstone of that session in the same tab.
/// A user exit stays one when Limux cleans the session up afterwards.
fn mark_ended(ended: &mut Vec<EndedAgentHookSession>, mut entry: EndedAgentHookSession) {
    let tab = tab_identity(&entry.surface_id);
    ended.retain(|other| {
        let same = other.session_id == entry.session_id && tab_identity(&other.surface_id) == tab;
        entry.user_exit |= same && other.user_exit;
        !same
    });
    ended.push(entry);
}

/// Ends the sessions `sweep` covers. Returns whether any ended.
fn end_replaced_sessions(
    file: &mut AgentHookSessionFile,
    sweep: &ReplacedSessionsSweep,
    now: f64,
) -> bool {
    if sweep.tab.is_empty() {
        return false;
    }
    let replaced: Vec<String> = file
        .sessions
        .iter()
        .filter(|(_, record)| {
            tab_identity(&record.surface_id) == sweep.tab
                && record.updated_at <= sweep.up_to
                && !runs_in_another_process(record, sweep.pid)
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in &replaced {
        if let Some(record) = file.sessions.remove(key) {
            mark_ended(&mut file.ended_sessions, ended_entry(record, now));
        }
    }
    !replaced.is_empty()
}

/// The session still runs, in another process than the one that ended: an
/// agent that started the ending one, or one suspended with Ctrl+Z.
fn runs_in_another_process(record: &AgentHookSessionRecord, ended_pid: Option<u32>) -> bool {
    record
        .pid
        .is_some_and(|pid| Some(pid) != ended_pid && process_running_since(pid, record.updated_at))
}

/// `pid` is alive and started before `seen_at`: a process that started later
/// reuses the number of the one that ran the session.
fn process_running_since(pid: u32, seen_at: f64) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    if process_is_dead(&stat) {
        return false;
    }
    match (process_start_seconds(&stat), boot_time_seconds()) {
        // One second of slack for the start time's clock-tick rounding.
        (Some(start), Some(boot)) => boot + start <= seen_at + 1.0,
        _ => true,
    }
}

/// A zombie or dead process (`/proc/<pid>/stat` field 3) still has its start time.
fn process_is_dead(stat: &str) -> bool {
    stat.rfind(')')
        .and_then(|end| stat.get(end + 2..))
        .and_then(|rest| rest.split_whitespace().next())
        .is_some_and(|state| matches!(state, "Z" | "X" | "x"))
}

/// Seconds after boot the process started (`/proc/<pid>/stat` field 22, in
/// USER_HZ ticks, which Linux fixes at 100 for user space).
fn process_start_seconds(stat: &str) -> Option<f64> {
    let after_name = stat.get(stat.rfind(')')? + 2..)?;
    let ticks: u64 = after_name.split_whitespace().nth(19)?.parse().ok()?;
    Some(ticks as f64 / 100.0)
}

fn boot_time_seconds() -> Option<f64> {
    fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse::<f64>()
        .ok()
}

fn ended_entry(record: AgentHookSessionRecord, now: f64) -> EndedAgentHookSession {
    EndedAgentHookSession {
        session_id: record.session_id,
        workspace_id: record.workspace_id,
        surface_id: record.surface_id,
        updated_at: now,
        user_exit: false,
        pid: record.pid,
    }
}

/// A snapshot must not bring back a session the user quit in that terminal, or
/// one its own process already ended there (it may still name an earlier
/// session in its launch environment while it exits).
/// The tombstones of `session_id` in the terminal of `surface_id`.
fn ended_in_tab<'a>(
    ended: &'a [EndedAgentHookSession],
    session_id: &'a str,
    surface_id: &'a str,
) -> impl Iterator<Item = &'a EndedAgentHookSession> {
    let tab = tab_identity(surface_id);
    ended.iter().filter(move |entry| {
        entry.session_id == session_id && tab_identity(&entry.surface_id) == tab
    })
}

fn snapshot_is_ended(ended: &[EndedAgentHookSession], record: &AgentHookSessionRecord) -> bool {
    let tab = tab_identity(&record.surface_id);
    ended_in_tab(ended, &record.session_id, &record.surface_id)
        .any(|entry| entry.user_exit || (entry.pid.is_some() && entry.pid == record.pid))
        // A process the user quit in this terminal can't bring back an earlier
        // session it still names while it exits.
        || ended.iter().any(|entry| {
            entry.user_exit
                && entry.pid.is_some()
                && entry.pid == record.pid
                && tab_identity(&entry.surface_id) == tab
        })
}

fn exited_by_user(ended: &[EndedAgentHookSession], session_id: &str, surface_id: &str) -> bool {
    ended_in_tab(ended, session_id, surface_id).any(|entry| entry.user_exit)
}

fn prune_ended_sessions(
    ended: &mut Vec<EndedAgentHookSession>,
    now: f64,
    load_refs: impl FnOnce() -> SessionReferences,
) {
    let cutoff = now - ENDED_SESSION_RETENTION_SECS;
    let expired = |entry: &EndedAgentHookSession| {
        now > 0.0 && !(entry.updated_at <= 0.0 || entry.updated_at >= cutoff)
    };
    if ended.len() <= MAX_ENDED_SESSIONS && !ended.iter().any(expired) {
        return;
    }
    let refs = load_refs();
    ended.retain(|entry| !expired(entry) || refs.is_referenced(entry));
    if ended.len() > MAX_ENDED_SESSIONS {
        let mut drop_budget = ended.len() - MAX_ENDED_SESSIONS;
        ended.retain(|entry| {
            if drop_budget > 0 && !refs.is_referenced(entry) {
                drop_budget -= 1;
                false
            } else {
                true
            }
        });
    }
}

pub(crate) fn tab_identity(surface_id: &str) -> &str {
    let surface_id = surface_id.trim();
    surface_id.rsplit(':').next().unwrap_or(surface_id)
}

pub(crate) fn launch_record_from_process(
    kind: AgentKind,
    proc_args: Option<&[String]>,
    proc_cwd: Option<&str>,
    proc_env: Option<&BTreeMap<String, String>>,
) -> Option<AgentLaunchCommandRecord> {
    let args = proc_args
        .and_then(|raw| normalize_captured_process_args(kind, raw))
        .unwrap_or_else(|| vec![kind.fallback_executable().to_string()]);
    let sanitized = sanitize_launch_arguments(kind, &args);
    let executable = sanitized.first().cloned()?;
    let environment = proc_env.map(filter_allowed_environment).unwrap_or_default();

    Some(AgentLaunchCommandRecord {
        executable,
        arguments: sanitized,
        cwd: proc_cwd.and_then(normalized),
        environment,
        captured_at: Some(now_seconds()),
    })
}

pub(crate) fn launch_record_from_context(
    kind: AgentKind,
    payload_cwd: Option<&str>,
    proc_args: Option<&[String]>,
    proc_cwd: Option<&str>,
    proc_env: Option<&BTreeMap<String, String>>,
) -> Option<AgentLaunchCommandRecord> {
    let args = std::env::var("LIMUX_AGENT_LAUNCH_ARGV")
        .ok()
        .map(split_nul_or_space_separated)
        .filter(|args| !args.is_empty())
        .or_else(|| proc_args.and_then(|raw| normalize_captured_process_args(kind, raw)))
        .unwrap_or_else(|| vec![kind.fallback_executable().to_string()]);
    let sanitized = sanitize_launch_arguments(kind, &args);
    let executable = std::env::var("LIMUX_AGENT_LAUNCH_EXECUTABLE")
        .ok()
        .and_then(|value| normalized(&value))
        .or_else(|| sanitized.first().cloned())?;
    let mut environment = filter_allowed_environment(std::env::vars());
    if let Some(proc_env) = proc_env {
        environment.extend(filter_allowed_environment(proc_env));
    }

    Some(AgentLaunchCommandRecord {
        executable,
        arguments: sanitized,
        cwd: std::env::var("LIMUX_AGENT_LAUNCH_CWD")
            .ok()
            .and_then(|value| normalized(&value))
            .or_else(|| payload_cwd.and_then(normalized))
            .or_else(|| proc_cwd.and_then(normalized))
            .or_else(|| {
                std::env::var("PWD")
                    .ok()
                    .and_then(|value| normalized(&value))
            }),
        environment,
        captured_at: Some(now_seconds()),
    })
}

pub(crate) fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default()
}

fn state_dir() -> PathBuf {
    if let Some(dir) = dirs::state_dir() {
        return dir.join("limux");
    }
    if let Some(home) = dirs::home_dir() {
        return home.join(".local/state/limux");
    }
    PathBuf::from(".limux")
}

fn session_persistence_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LIMUX_SESSION_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(data_dir) = dirs::data_dir() {
        return data_dir.join("limux");
    }
    if let Some(home) = dirs::home_dir() {
        return home.join(".local/share/limux");
    }
    PathBuf::from(".limux")
}

fn safe_store_name(agent: &str) -> String {
    agent
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
        .collect::<String>()
}

fn record_unchanged_and_newest(
    sessions: &BTreeMap<String, AgentHookSessionRecord>,
    session_id: &str,
    next: &AgentHookSessionRecord,
) -> bool {
    let Some(existing) = sessions.get(session_id) else {
        return false;
    };
    let same_launch_command = match (&existing.launch_command, &next.launch_command) {
        (Some(a), Some(b)) => {
            a.executable == b.executable
                && a.arguments == b.arguments
                && a.cwd == b.cwd
                && a.environment == b.environment
        }
        (None, None) => true,
        _ => false,
    };
    if existing.session_id != next.session_id
        || existing.workspace_id != next.workspace_id
        || existing.surface_id != next.surface_id
        || existing.cwd != next.cwd
        || existing.pid != next.pid
        || !same_launch_command
    {
        return false;
    }
    let target_tab = tab_identity(&existing.surface_id);
    !sessions.iter().any(|(other_id, other)| {
        other_id != session_id
            && (other.surface_id == existing.surface_id
                || tab_identity(&other.surface_id) == target_tab)
            && other.updated_at >= existing.updated_at
    })
}

fn sibling_store_has_newer_surface_session(
    store_path: &Path,
    existing: &AgentHookSessionRecord,
) -> bool {
    let Some(parent) = store_path.parent() else {
        return false;
    };
    if !existing.updated_at.is_finite() {
        return true;
    }
    // Allow 2 seconds of slack for coarse filesystem mtime granularity.
    let threshold = UNIX_EPOCH + Duration::from_secs_f64((existing.updated_at - 2.0).max(0.0));
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let target_tab = tab_identity(&existing.surface_id);
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let path = entry.path();
        if path == store_path {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.ends_with("-hook-sessions.json") {
            continue;
        }
        if let Ok(mtime) = entry.metadata().and_then(|meta| meta.modified()) {
            if mtime < threshold {
                continue;
            }
        }
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => return true,
        };
        let Ok(sibling) = serde_json::from_str::<AgentHookSessionFile>(&raw) else {
            return true;
        };
        if sibling.sessions.values().any(|other| {
            (other.surface_id == existing.surface_id
                || tab_identity(&other.surface_id) == target_tab)
                && other.updated_at >= existing.updated_at
        }) {
            return true;
        }
    }
    false
}

fn normalized(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn split_nul_or_space_separated(raw: String) -> Vec<String> {
    if raw.contains('\0') {
        raw.split('\0').filter_map(normalized).collect::<Vec<_>>()
    } else {
        raw.split_whitespace()
            .filter_map(normalized)
            .collect::<Vec<_>>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn hook_store_round_trips_session_records() {
        let dir = tempdir().expect("tempdir");
        let store = AgentHookSessionStore::new_for_dir("codex", dir.path());
        let record = AgentHookSessionRecord {
            session_id: "codex-session-1".to_string(),
            workspace_id: "workspace-1".to_string(),
            surface_id: "7:tab-a".to_string(),
            cwd: Some("/tmp/project".to_string()),
            pid: Some(1234),
            launch_command: Some(AgentLaunchCommandRecord {
                executable: "codex".to_string(),
                arguments: vec![
                    "codex".to_string(),
                    "--model".to_string(),
                    "gpt-5.5".to_string(),
                ],
                cwd: Some("/tmp/project".to_string()),
                environment: Default::default(),
                captured_at: Some(10.0),
            }),
            updated_at: 11.0,
        };

        store
            .update(&record.session_id, |_| record.clone())
            .expect("update");

        assert_eq!(
            store.lookup("codex-session-1").expect("lookup"),
            Some(record)
        );
    }

    fn test_record(session_id: &str) -> AgentHookSessionRecord {
        AgentHookSessionRecord {
            session_id: session_id.to_string(),
            workspace_id: "workspace".to_string(),
            surface_id: format!("1:{session_id}"),
            cwd: Some("/fresh-cwd".to_string()),
            pid: None,
            launch_command: None,
            updated_at: now_seconds(),
        }
    }

    #[test]
    fn cleanup_durably_invalidates_the_removed_binding() {
        let dir = tempdir().unwrap();
        let store = AgentHookSessionStore::new_for_dir("codex", dir.path());
        store.update("ended", |_| test_record("ended")).unwrap();
        store.remove("ended", None, None).unwrap();
        assert!(store.lookup("ended").unwrap().is_none());
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
        assert_eq!(json["ended_sessions"][0]["session_id"], "ended");
        assert_eq!(json["ended_sessions"][0]["surface_id"], "1:ended");
    }

    #[test]
    fn removing_a_session_ends_the_older_ones_it_replaced_in_that_terminal() {
        let dir = tempdir().unwrap();
        let store = AgentHookSessionStore::new_for_dir("claude", dir.path());
        let at = |session_id: &str, surface_id: &str, updated_at: f64| AgentHookSessionRecord {
            surface_id: surface_id.to_string(),
            updated_at,
            ..test_record(session_id)
        };
        // A ran in the tab, then /clear started B there. Another tab runs C,
        // and D started in the same tab after B (it is not B's to end).
        let records = [
            at("A", "1:tab", 10.0),
            at("B", "2:tab", 20.0),
            at("C", "1:other", 5.0),
            at("D", "1:tab", 30.0),
        ];
        for record in &records {
            store
                .update(&record.session_id, |_| record.clone())
                .unwrap();
        }

        store.remove("B", Some("workspace"), Some("1:tab")).unwrap();

        let file = store.load().unwrap();
        let live: Vec<&str> = file.sessions.keys().map(String::as_str).collect();
        assert_eq!(live, ["C", "D"]);
        let mut ended: Vec<&str> = file
            .ended_sessions
            .iter()
            .map(|ended| ended.session_id.as_str())
            .collect();
        ended.sort_unstable();
        assert_eq!(ended, ["A", "B"]);
    }

    #[test]
    fn removing_a_session_ends_older_sessions_of_other_agents_in_that_terminal() {
        let dir = tempdir().unwrap();
        let claude = AgentHookSessionStore::new_for_dir("claude", dir.path());
        let codex = AgentHookSessionStore::new_for_dir("codex", dir.path());
        let at = |session_id: &str, surface_id: &str, updated_at: f64| AgentHookSessionRecord {
            surface_id: surface_id.to_string(),
            updated_at,
            ..test_record(session_id)
        };
        // Codex ran in the tab, then Claude. Codex also runs in another tab,
        // and started again in this one after Claude (not Claude's to end).
        for record in [
            at("codex-old", "1:tab", 10.0),
            at("codex-other", "1:other", 5.0),
        ] {
            codex
                .update(&record.session_id, |_| record.clone())
                .unwrap();
        }
        let claude_record = at("claude", "2:tab", 20.0);
        claude.update("claude", |_| claude_record.clone()).unwrap();

        claude
            .end("claude", Some("workspace"), Some("2:tab"), true)
            .unwrap();
        let file = codex.load().unwrap();
        let live: Vec<&str> = file.sessions.keys().map(String::as_str).collect();
        assert_eq!(live, ["codex-other"]);
        assert_eq!(file.ended_sessions.len(), 1);
        assert_eq!(file.ended_sessions[0].session_id, "codex-old");
        assert!(!file.ended_sessions[0].user_exit);

        let codex_newer = at("codex-newer", "1:tab", 40.0);
        codex
            .update("codex-newer", |_| codex_newer.clone())
            .unwrap();
        let claude_again = at("claude-again", "1:tab", 30.0);
        claude
            .update("claude-again", |_| claude_again.clone())
            .unwrap();
        claude.remove("claude-again", None, None).unwrap();
        assert!(codex.lookup("codex-newer").unwrap().is_some());
    }

    #[test]
    fn a_session_the_user_quit_stays_ended_until_it_starts_again() {
        let dir = tempdir().unwrap();
        let store = AgentHookSessionStore::new_for_dir("claude", dir.path());
        let record = test_record("quit");
        store.update("quit", |_| record.clone()).unwrap();
        store
            .end("quit", Some("workspace"), Some(&record.surface_id), true)
            .unwrap();

        // A hook delivered after the exit, then a snapshot that saw the
        // process just before it ended: neither brings it back.
        store
            .update_from_hook("quit", false, |_| record.clone())
            .unwrap();
        assert_eq!(
            store.upsert_snapshot(record.clone(), false).unwrap(),
            SnapshotOutcome::Skipped
        );
        // Limux cleaning the session up afterwards keeps it a user exit.
        store
            .remove("quit", Some("workspace"), Some(&record.surface_id))
            .unwrap();
        store
            .update_from_hook("quit", false, |_| record.clone())
            .unwrap();
        assert!(store.lookup("quit").unwrap().is_none());
        assert!(store.load().unwrap().ended_sessions[0].user_exit);

        // Resumed in another tab, or started again here: restorable again.
        let elsewhere = AgentHookSessionRecord {
            surface_id: "9:elsewhere".to_string(),
            ..record.clone()
        };
        store
            .update_from_hook("quit", false, |_| elsewhere.clone())
            .unwrap();
        assert!(store.lookup("quit").unwrap().is_some());
        store.remove("quit", None, Some("9:elsewhere")).unwrap();
        store
            .update_from_hook("quit", true, |_| record.clone())
            .unwrap();
        assert!(store.lookup("quit").unwrap().is_some());
        assert!(store
            .load()
            .unwrap()
            .ended_sessions
            .iter()
            .all(|ended| { ended.surface_id != record.surface_id }));
    }

    #[test]
    fn an_older_session_another_process_still_runs_is_not_ended() {
        let dir = tempdir().unwrap();
        let claude = AgentHookSessionStore::new_for_dir("claude", dir.path());
        let codex = AgentHookSessionStore::new_for_dir("codex", dir.path());
        // This test's process stands in for a live agent; `gone` for one that
        // exited. Times are after this process started, as hooks write them.
        let running = std::process::id();
        let gone = u32::MAX;
        let base = now_seconds();
        let at = |session_id: &str, updated_at: f64, pid: u32| AgentHookSessionRecord {
            surface_id: "1:tab".to_string(),
            updated_at,
            pid: Some(pid),
            ..test_record(session_id)
        };
        // Codex started Claude in its terminal and still runs; an older Codex
        // session there crashed; one recorded long ago has its pid reused by a
        // newer process; Claude's /clear left A in the same process as B.
        for record in [
            at("codex-outer", base, running),
            at("codex-crashed", base - 5.0, gone),
            at("codex-reused-pid", 10.0, running),
        ] {
            codex
                .update(&record.session_id, |_| record.clone())
                .unwrap();
        }
        for record in [
            at("A", base + 5.0, gone - 1),
            at("B", base + 10.0, gone - 1),
        ] {
            claude
                .update(&record.session_id, |_| record.clone())
                .unwrap();
        }

        claude
            .end("B", Some("workspace"), Some("1:tab"), true)
            .unwrap();
        assert!(claude.lookup("A").unwrap().is_none());
        let live: Vec<String> = codex.load().unwrap().sessions.into_keys().collect();
        assert_eq!(live, ["codex-outer"]);
    }

    #[test]
    fn process_start_time_is_read_after_a_name_with_spaces() {
        let stat = "4242 (claude (main) x) S 1 4242 4242 0 -1 4194560 100 0 0 0 5 3 0 0 20 0 \
                    12 0 123456 1000000 2000";
        assert_eq!(process_start_seconds(stat), Some(1234.56));
        assert_eq!(process_start_seconds("4242 (x) S 1"), None);
        assert!(process_running_since(std::process::id(), now_seconds()));
        assert!(!process_running_since(std::process::id(), 10.0));
        assert!(!process_running_since(u32::MAX, now_seconds()));
    }

    #[test]
    fn an_exit_in_another_terminal_keeps_the_binding_of_this_one() {
        let dir = tempdir().unwrap();
        let store = AgentHookSessionStore::new_for_dir("claude", dir.path());
        let record = AgentHookSessionRecord {
            surface_id: "1:tab-a".to_string(),
            ..test_record("shared")
        };
        store.update("shared", |_| record.clone()).unwrap();

        store
            .end("shared", Some("workspace"), Some("2:tab-b"), true)
            .unwrap();
        let file = store.load().unwrap();
        assert_eq!(file.sessions["shared"].surface_id, "1:tab-a");
        assert_eq!(file.ended_sessions.len(), 1);
        assert_eq!(file.ended_sessions[0].surface_id, "2:tab-b");
    }

    #[test]
    fn a_snapshot_of_the_process_that_ended_a_session_does_not_bring_it_back() {
        let dir = tempdir().unwrap();
        let store = AgentHookSessionStore::new_for_dir("claude", dir.path());
        let at = |session_id: &str, updated_at: f64, pid: u32| AgentHookSessionRecord {
            surface_id: "1:tab".to_string(),
            updated_at,
            pid: Some(pid),
            ..test_record(session_id)
        };
        // One Claude process (pid 4000) ran A, then B after /clear; B quits.
        store.update("A", |_| at("A", 10.0, 4000)).unwrap();
        store.update("B", |_| at("B", 20.0, 4000)).unwrap();
        store
            .end("B", Some("workspace"), Some("1:tab"), true)
            .unwrap();

        // While it exits, a snapshot still finds A in its launch environment.
        let late = at("A", 30.0, 4000);
        assert_eq!(
            store.upsert_snapshot(late.clone(), true).unwrap(),
            SnapshotOutcome::Skipped
        );
        assert_eq!(
            store.upsert_snapshot(late, false).unwrap(),
            SnapshotOutcome::Skipped
        );
        assert!(store.lookup("A").unwrap().is_none());
        // `claude --resume A` later runs in a new process: that one counts.
        let resumed = at("A", 40.0, 4100);
        assert_eq!(
            store.upsert_snapshot(resumed.clone(), true).unwrap(),
            SnapshotOutcome::Recorded(Vec::new())
        );
        assert!(matches!(
            store.upsert_snapshot(resumed, false).unwrap(),
            SnapshotOutcome::Recorded(_)
        ));
        assert!(store.lookup("A").unwrap().is_some());
    }

    #[test]
    fn ended_sessions_are_bounded_to_recent_entries() {
        let dir = tempdir().unwrap();
        let store = AgentHookSessionStore::new_for_dir("codex", dir.path());
        for i in 0..(MAX_ENDED_SESSIONS + 20) {
            let sid = format!("sess-{i}");
            let surf = format!("1:tab-{i}");
            store.remove(&sid, Some("ws"), Some(&surf)).unwrap();
        }
        let persisted = store.load().unwrap();
        assert_eq!(persisted.ended_sessions.len(), MAX_ENDED_SESSIONS);
        assert_eq!(persisted.ended_sessions[0].session_id, "sess-20");
    }

    #[test]
    fn session_references_are_loaded_only_when_tombstones_can_be_pruned() {
        let now = ENDED_SESSION_RETENTION_SECS * 2.0;
        let cutoff = now - ENDED_SESSION_RETENTION_SECS;
        for (count, updated_at, should_load, retained) in [
            (0, now, false, 0),
            (MAX_ENDED_SESSIONS, now, false, MAX_ENDED_SESSIONS),
            (MAX_ENDED_SESSIONS, 0.0, false, MAX_ENDED_SESSIONS),
            (1, cutoff, false, 1),
            (1, cutoff - 1.0, true, 0),
            (MAX_ENDED_SESSIONS + 1, now, true, MAX_ENDED_SESSIONS),
        ] {
            let mut ended = (0..count)
                .map(|index| EndedAgentHookSession {
                    session_id: format!("session-{index}"),
                    workspace_id: "workspace".to_string(),
                    surface_id: format!("1:tab-{index}"),
                    updated_at,
                    user_exit: false,
                    pid: None,
                })
                .collect();
            let mut loaded = false;
            prune_ended_sessions(&mut ended, now, || {
                loaded = true;
                SessionReferences::Known {
                    tab_ids: BTreeSet::new(),
                    session_ids: BTreeSet::new(),
                }
            });
            assert_eq!(
                loaded, should_load,
                "count={count}, updated_at={updated_at}"
            );
            assert_eq!(ended.len(), retained);
        }
    }

    #[test]
    fn ended_sessions_retain_tombstones_for_open_session_tabs_across_cap_and_cutoff() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("session.json"),
            serde_json::json!({
                "version": 1,
                "workspaces": [{
                    "id": "ws",
                    "name": "Workspace 1",
                    "layout": {
                        "kind": "split",
                        "orientation": "horizontal",
                        "ratio": 0.5,
                        "start": {
                            "kind": "pane",
                            "pane_id": 1,
                            "active_tab_id": "tab-open",
                            "tabs": [{
                                "id": "tab-open",
                                "tab_kind": "terminal",
                                "cwd": "/tmp"
                            }]
                        },
                        "end": {
                            "kind": "pane",
                            "pane_id": 2,
                            "active_tab_id": "tab-other",
                            "tabs": [{
                                "id": "tab-other",
                                "tab_kind": "terminal",
                                "agent": {
                                    "kind": "codex",
                                    "session_id": "sess-persisted",
                                    "restore_on_startup": true
                                }
                            }]
                        }
                    }
                }]
            })
            .to_string(),
        )
        .unwrap();

        let store = AgentHookSessionStore::new_for_dir("codex", dir.path());
        let stale_file = AgentHookSessionFile {
            version: 1,
            sessions: BTreeMap::new(),
            ended_sessions: vec![
                EndedAgentHookSession {
                    session_id: "sess-open".to_string(),
                    workspace_id: "ws".to_string(),
                    surface_id: "1:tab-open".to_string(),
                    updated_at: 10.0,
                    user_exit: false,
                    pid: None,
                },
                EndedAgentHookSession {
                    session_id: "sess-persisted".to_string(),
                    workspace_id: "ws".to_string(),
                    surface_id: "2:closed-tab".to_string(),
                    updated_at: 10.0,
                    user_exit: false,
                    pid: None,
                },
                EndedAgentHookSession {
                    session_id: "sess-stale-unreferenced".to_string(),
                    workspace_id: "ws".to_string(),
                    surface_id: "3:tab-closed".to_string(),
                    updated_at: 10.0,
                    user_exit: false,
                    pid: None,
                },
            ],
        };
        store.save(&stale_file).unwrap();

        for i in 0..(MAX_ENDED_SESSIONS + 20) {
            let sid = format!("sess-extra-{i}");
            let surf = format!("9:tab-extra-{i}");
            store.remove(&sid, Some("ws"), Some(&surf)).unwrap();
        }

        let persisted = store.load().unwrap();
        assert_eq!(persisted.ended_sessions.len(), MAX_ENDED_SESSIONS);
        assert!(persisted
            .ended_sessions
            .iter()
            .any(|entry| entry.session_id == "sess-open"));
        assert!(persisted
            .ended_sessions
            .iter()
            .any(|entry| entry.session_id == "sess-persisted"));
        assert!(!persisted
            .ended_sessions
            .iter()
            .any(|entry| entry.session_id == "sess-stale-unreferenced"));

        // Once the open tabs are closed and session.json no longer references them,
        // subsequent updates prune those stale tombstones normally.
        fs::write(
            dir.path().join("session.json"),
            r#"{"version":1,"workspaces":[]}"#,
        )
        .unwrap();
        store
            .remove("sess-final", Some("ws"), Some("9:tab-final"))
            .unwrap();
        let after_close = store.load().unwrap();
        assert!(!after_close
            .ended_sessions
            .iter()
            .any(|entry| entry.session_id == "sess-open"));
        assert!(!after_close
            .ended_sessions
            .iter()
            .any(|entry| entry.session_id == "sess-persisted"));
    }

    #[test]
    fn ended_sessions_fail_closed_when_session_file_is_unparseable() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("session.json"), "{corrupt").unwrap();
        let store = AgentHookSessionStore::new_for_dir("codex", dir.path());
        store
            .save(&AgentHookSessionFile {
                version: 1,
                sessions: BTreeMap::new(),
                ended_sessions: vec![EndedAgentHookSession {
                    session_id: "sess-keep".to_string(),
                    workspace_id: "ws".to_string(),
                    surface_id: "1:tab-keep".to_string(),
                    updated_at: 10.0,
                    user_exit: false,
                    pid: None,
                }],
            })
            .unwrap();
        store
            .remove("sess-new", Some("ws"), Some("1:tab-new"))
            .unwrap();
        let persisted = store.load().unwrap();
        assert!(persisted
            .ended_sessions
            .iter()
            .any(|entry| entry.session_id == "sess-keep"));
    }

    #[test]
    fn cleanup_without_a_record_keeps_scoped_invalidations_until_matching_upsert() {
        let dir = tempdir().unwrap();
        let store = AgentHookSessionStore::new_for_dir("codex", dir.path());
        store
            .remove("ended", Some("old-workspace"), Some("1:tab-a"))
            .unwrap();
        store
            .remove("ended", Some("other-workspace"), Some("2:tab-b"))
            .unwrap();
        store
            .remove("other", Some("old-workspace"), Some("1:tab-a"))
            .unwrap();
        let persisted = AgentHookSessionStore::new_for_dir("codex", dir.path());
        assert_eq!(persisted.load().unwrap().ended_sessions.len(), 3);

        // Restarting the same tab clears its cleanup after a pane/workspace
        // change, while other sessions and tabs keep their cleanup markers.
        persisted
            .update("ended", |_| {
                let mut record = test_record("ended");
                record.workspace_id = "new-workspace".into();
                record.surface_id = "99:tab-a".into();
                record
            })
            .unwrap();
        let ended = persisted.load().unwrap().ended_sessions;
        assert_eq!(ended.len(), 2);
        assert!(ended
            .iter()
            .any(|record| record.session_id == "ended" && record.surface_id == "2:tab-b"));
        assert!(ended.iter().any(|record| record.session_id == "other"));
    }

    #[test]
    fn launch_record_captures_ancestor_proc_args_cwd_and_env() {
        let proc_args = vec![
            "/usr/local/bin/agy".to_string(),
            "--sandbox".to_string(),
            "--model".to_string(),
            "gemini-2.5-pro".to_string(),
            "--effort".to_string(),
            "high".to_string(),
            "--api-key".to_string(),
            "super-secret".to_string(),
            "initial prompt".to_string(),
        ];
        let mut proc_env = BTreeMap::new();
        proc_env.insert(
            "GEMINI_CLI_HOME".to_string(),
            "/tmp/gemini-home".to_string(),
        );
        proc_env.insert("AGY_CONFIG_DIR".to_string(), "/tmp/agy-cfg".to_string());
        proc_env.insert(
            "GEMINI_CONFIG_DIR".to_string(),
            "/tmp/gemini-cfg".to_string(),
        );

        let record = launch_record_from_context(
            AgentKind::Agy,
            None,
            Some(&proc_args),
            Some("/tmp/proc-cwd"),
            Some(&proc_env),
        )
        .expect("launch record");

        assert_eq!(record.executable, "/usr/local/bin/agy");
        assert_eq!(
            record.arguments,
            vec![
                "/usr/local/bin/agy",
                "--sandbox",
                "--model",
                "gemini-2.5-pro",
                "--effort",
                "high",
            ]
        );
        assert_eq!(record.cwd.as_deref(), Some("/tmp/proc-cwd"));
        assert_eq!(
            record
                .environment
                .get("GEMINI_CLI_HOME")
                .map(String::as_str),
            Some("/tmp/gemini-home")
        );
        assert!(!record.environment.contains_key("AGY_CONFIG_DIR"));
        assert!(!record.environment.contains_key("GEMINI_CONFIG_DIR"));
    }

    #[test]
    fn launch_record_omits_credentials_from_captured_codex_config() {
        const CHILD: &str = "LIMUX_TEST_CAPTURE_CONFIG_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agent_hooks::tests::launch_record_omits_credentials_from_captured_codex_config",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("LIMUX_AGENT_LAUNCH_ARGV")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let proc_args = [
            "codex",
            "-c",
            r#"model_providers.custom.http_headers={Authorization="Bearer sentinel"}"#,
            "--config",
            r#"model_reasoning_effort="high""#,
            "--full-auto",
        ]
        .map(str::to_string);
        let record =
            launch_record_from_context(AgentKind::Codex, None, Some(&proc_args), None, None)
                .expect("launch record");
        assert_eq!(
            record.arguments,
            [
                "codex",
                "--config",
                r#"model_reasoning_effort="high""#,
                "--full-auto",
            ]
        );
    }

    fn await_marker(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    struct Worker(std::process::Child);

    impl Worker {
        fn start(dir: &Path, action: &str) -> Self {
            Self(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "agent_hooks::tests::hook_store_process_worker",
                        "--nocapture",
                    ])
                    .env("LIMUX_HOOK_TEST_DIR", dir)
                    .env("LIMUX_HOOK_TEST_ACTION", action)
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        }

        fn finish(&mut self) {
            assert!(self.0.wait().unwrap().success());
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // Run in separate processes so these tests exercise OS lock semantics,
    // including descriptor release on termination, rather than a thread mutex.
    #[test]
    fn hook_store_process_worker() {
        let Ok(dir) = std::env::var("LIMUX_HOOK_TEST_DIR") else {
            return;
        };
        let dir = Path::new(&dir);
        let action = std::env::var("LIMUX_HOOK_TEST_ACTION").unwrap();
        let store = AgentHookSessionStore::new_for_dir("codex", dir);
        if action == "hold" {
            store
                .update("first", |_| {
                    fs::write(dir.join("held"), "").unwrap();
                    await_marker(&dir.join("release"));
                    test_record("first")
                })
                .unwrap();
            return;
        }

        // The first worker has entered its merge closure. Verify it actually
        // holds the kernel lock before allowing the parent to release it.
        let probe = File::options()
            .read(true)
            .write(true)
            .open(store.path.with_extension("lock"))
            .unwrap();
        assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
        fs::write(dir.join("contended"), "").unwrap();
        match action.as_str() {
            "insert" => store.update("second", |_| test_record("second")).unwrap(),
            "merge" => store
                .update("first", |existing| {
                    let mut record = existing.expect("must see committed first update").clone();
                    assert_eq!(record.cwd.as_deref(), Some("/fresh-cwd"));
                    record.pid = Some(42);
                    record
                })
                .unwrap(),
            "remove" => store.remove("remove-me", None, None).unwrap(),
            _ => panic!("unknown worker action"),
        }
    }

    #[test]
    fn concurrent_process_transactions_preserve_sessions_merges_and_cleanup() {
        for action in ["insert", "merge", "remove"] {
            let dir = tempdir().unwrap();
            let store = AgentHookSessionStore::new_for_dir("codex", dir.path());
            store
                .update("remove-me", |_| test_record("remove-me"))
                .unwrap();
            let mut first = Worker::start(dir.path(), "hold");
            await_marker(&dir.path().join("held"));
            let mut second = Worker::start(dir.path(), action);
            await_marker(&dir.path().join("contended"));
            fs::write(dir.path().join("release"), "").unwrap();
            first.finish();
            second.finish();

            let first = store.lookup("first").unwrap().unwrap();
            assert_eq!(first.cwd.as_deref(), Some("/fresh-cwd"));
            match action {
                "insert" => assert!(store.lookup("second").unwrap().is_some()),
                "merge" => assert_eq!(first.pid, Some(42)),
                "remove" => assert!(store.lookup("remove-me").unwrap().is_none()),
                _ => unreachable!(),
            }
            if action != "remove" {
                assert!(store.lookup("remove-me").unwrap().is_some());
            }
        }
    }

    #[test]
    fn killed_writer_releases_lock_without_deleting_lock_file() {
        let dir = tempdir().unwrap();
        let store = AgentHookSessionStore::new_for_dir("codex", dir.path());
        let mut holder = Worker::start(dir.path(), "hold");
        await_marker(&dir.path().join("held"));
        holder.0.kill().unwrap();
        holder.0.wait().unwrap();
        assert!(store.path.with_extension("lock").exists());
        store.update("next", |_| test_record("next")).unwrap();
        assert!(store.lookup("next").unwrap().is_some());
    }

    #[test]
    fn lock_timeout_does_not_modify_session_store() {
        let dir = tempdir().unwrap();
        let store = AgentHookSessionStore::new_for_dir("codex", dir.path());
        store.update("saved", |_| test_record("saved")).unwrap();
        let before = fs::read(&store.path).unwrap();
        let _holder = Worker::start(dir.path(), "hold");
        await_marker(&dir.path().join("held"));
        let result = store.update("blocked", |_| panic!("must not merge without lock"));
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert_eq!(fs::read(&store.path).unwrap(), before);
    }

    #[test]
    fn sanitizer_drops_prompts_credentials_and_existing_resume_selectors() {
        let args = vec![
            "codex".to_string(),
            "--model".to_string(),
            "gpt-5.5".to_string(),
            "--api-key".to_string(),
            "secret".to_string(),
            "resume".to_string(),
            "old-session".to_string(),
            "--dangerously-bypass-approvals-and-sandbox".to_string(),
            "write a prompt".to_string(),
        ];

        let sanitized = sanitize_launch_arguments(AgentKind::Codex, &args);

        assert_eq!(
            sanitized,
            vec![
                "codex".to_string(),
                "--model".to_string(),
                "gpt-5.5".to_string(),
                "--dangerously-bypass-approvals-and-sandbox".to_string(),
            ]
        );
    }

    #[test]
    fn resume_command_preserves_safe_launch_flags_and_cwd() {
        let launch = AgentLaunchCommandRecord {
            executable: "codex".to_string(),
            arguments: vec![
                "codex".to_string(),
                "--model".to_string(),
                "gpt-5.5".to_string(),
                "--config".to_string(),
                "profile=work".to_string(),
            ],
            cwd: Some("/tmp/project one".to_string()),
            environment: Default::default(),
            captured_at: Some(20.0),
        };

        let command = build_resume_command(
            AgentKind::Codex,
            "sess-123",
            Some(&launch),
            Some("/tmp/project one"),
        )
        .expect("resume command");

        assert_eq!(
            command,
            "cd '/tmp/project one' && 'codex' 'resume' '--model' 'gpt-5.5' '--config' 'profile=work' 'sess-123'"
        );
    }

    #[test]
    fn update_skips_rewriting_unchanged_newest_record_and_rewrites_when_superseded() {
        let dir = tempdir().expect("tempdir");
        let store = AgentHookSessionStore::new_for_dir("claude", dir.path());

        let mut initial = test_record("sess-a");
        initial.surface_id = "1:tab-shared".to_string();
        initial.updated_at = 100.0;
        store
            .update("sess-a", |_| initial.clone())
            .expect("initial save");
        let first_bytes = fs::read(&store.path).expect("read initial state");

        // Same binding with a newer timestamp does not rewrite the file on disk.
        let mut repeat = initial.clone();
        repeat.updated_at = 200.0;
        store.update("sess-a", |_| repeat).expect("noop update");
        let after_noop = fs::read(&store.path).expect("read after noop");
        assert_eq!(after_noop, first_bytes);

        // Once another session on the same surface is newer, updating sess-a
        // again must persist its newer updated_at so restore picks sess-a.
        let mut competing = test_record("sess-b");
        competing.surface_id = "1:tab-shared".to_string();
        competing.updated_at = 150.0;
        store
            .update("sess-b", |_| competing)
            .expect("competing save");

        let mut promoted = initial.clone();
        promoted.updated_at = 300.0;
        store
            .update("sess-a", |_| promoted)
            .expect("promote sess-a");
        let persisted = store.lookup("sess-a").expect("lookup").expect("record");
        assert_eq!(persisted.updated_at, 300.0);
    }

    #[test]
    fn update_rewrites_when_sibling_agent_store_has_newer_surface_session() {
        let dir = tempdir().expect("tempdir");
        let claude = AgentHookSessionStore::new_for_dir("claude", dir.path());
        let codex = AgentHookSessionStore::new_for_dir("codex", dir.path());

        let mut initial = test_record("sess-claude");
        initial.surface_id = "1:tab-shared".to_string();
        initial.updated_at = 100.0;
        claude
            .update("sess-claude", |_| initial.clone())
            .expect("initial claude save");
        let after_initial = fs::read(&claude.path).expect("read initial claude state");

        // A sibling agent session on a different surface must not force a rewrite.
        let mut other_surface = test_record("sess-codex-other");
        other_surface.surface_id = "1:tab-other".to_string();
        other_surface.updated_at = 150.0;
        codex
            .update("sess-codex-other", |_| other_surface)
            .expect("save sibling on other surface");

        let mut repeat_other = initial.clone();
        repeat_other.updated_at = 180.0;
        claude
            .update("sess-claude", |_| repeat_other)
            .expect("noop update with unrelated sibling");
        assert_eq!(
            fs::read(&claude.path).expect("read after unrelated sibling"),
            after_initial
        );

        // Once a sibling agent writes a newer session on the same surface, the next
        // claude update must persist its newer updated_at so restore picks claude.
        let mut competing_sibling = test_record("sess-codex-shared");
        competing_sibling.surface_id = "1:tab-shared".to_string();
        competing_sibling.updated_at = 150.0;
        codex
            .update("sess-codex-shared", |_| competing_sibling)
            .expect("save sibling on shared surface");

        let mut promoted = initial.clone();
        promoted.updated_at = 250.0;
        claude
            .update("sess-claude", |_| promoted)
            .expect("promote claude over sibling");
        let persisted = claude
            .lookup("sess-claude")
            .expect("lookup")
            .expect("record");
        assert_eq!(persisted.updated_at, 250.0);
    }

    #[test]
    fn upsert_snapshot_supersedes_same_tab_across_panes_and_moves_the_tombstone_to_the_old_session()
    {
        let dir = tempdir().expect("tempdir");
        let store = AgentHookSessionStore::new_for_dir("agy", dir.path());

        let mut old = test_record("old-conv");
        old.workspace_id = "ws-1".to_string();
        old.surface_id = "1:tab-a".to_string();
        old.pid = Some(500);
        store.update("old-conv", |_| old).expect("seed old");
        store
            .remove("new-conv", Some("ws-1"), Some("1:tab-a"))
            .expect("seed ended tombstone");

        // Tab moved from pane 1 to pane 2 while preserving `tab-a`.
        assert_eq!(
            store
                .session_for_live_pid(500, "ws-1", "2:tab-a")
                .expect("lookup live pid across pane move"),
            Some("old-conv".to_string())
        );

        let mut replacement = test_record("  new-conv  ");
        replacement.workspace_id = "ws-1".to_string();
        replacement.surface_id = "2:tab-a".to_string();
        replacement.pid = Some(600);
        let superseded = store
            .upsert_snapshot(replacement, false)
            .expect("upsert snapshot");
        let SnapshotOutcome::Recorded(superseded) = superseded else {
            panic!("not ended by the user");
        };
        assert_eq!(superseded, vec!["old-conv".to_string()]);

        assert!(store.lookup("old-conv").expect("lookup old").is_none());
        let saved = store
            .lookup("new-conv")
            .expect("lookup new")
            .expect("saved record");
        assert_eq!(saved.session_id, "new-conv");
        assert_eq!(saved.surface_id, "2:tab-a");

        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(&store.path).expect("read store")).expect("json");
        // The new session's tombstone is cleared; the one it replaced gets one.
        assert_eq!(raw["ended_sessions"].as_array().map(Vec::len), Some(1));
        assert_eq!(raw["ended_sessions"][0]["session_id"], "old-conv");
    }

    #[test]
    fn upsert_snapshot_lets_a_process_switch_back_to_a_session_it_superseded() {
        let dir = tempdir().expect("tempdir");
        let store = AgentHookSessionStore::new_for_dir("agy", dir.path());
        let snap = |id: &str| {
            let mut r = test_record(id);
            r.workspace_id = "ws-1".to_string();
            r.surface_id = "1:tab-a".to_string();
            r.pid = Some(500);
            r
        };
        assert!(matches!(
            store.upsert_snapshot(snap("conv-a"), false).unwrap(),
            SnapshotOutcome::Recorded(_)
        ));
        assert!(matches!(
            store.upsert_snapshot(snap("conv-b"), false).unwrap(),
            SnapshotOutcome::Recorded(_)
        ));
        let back = store.upsert_snapshot(snap("conv-a"), false).unwrap();
        assert!(
            matches!(back, SnapshotOutcome::Recorded(_)),
            "switching back to A was skipped: {back:?}"
        );
        assert!(store.lookup("conv-a").unwrap().is_some());
        assert!(store.lookup("conv-b").unwrap().is_none());
    }

    #[test]
    fn snapshot_skips_a_superseded_session_of_a_process_the_user_quit() {
        let dir = tempdir().expect("tempdir");
        let store = AgentHookSessionStore::new_for_dir("claude", dir.path());
        let snap = |id: &str| {
            let mut r = test_record(id);
            r.workspace_id = "ws-1".to_string();
            r.surface_id = "1:tab-a".to_string();
            r.pid = Some(500);
            r
        };
        store.upsert_snapshot(snap("conv-a"), false).unwrap();
        store.upsert_snapshot(snap("conv-b"), false).unwrap();
        store
            .end("conv-b", Some("ws-1"), Some("1:tab-a"), true)
            .unwrap();
        assert_eq!(
            store.upsert_snapshot(snap("conv-a"), false).unwrap(),
            SnapshotOutcome::Skipped
        );
        assert!(store.lookup("conv-a").unwrap().is_none());
    }

    #[test]
    fn process_is_dead_reads_the_stat_state() {
        assert!(process_is_dead("123 (claude) Z 1 2 3"));
        assert!(process_is_dead("123 (a) b) X 1"));
        assert!(!process_is_dead("123 (claude) S 1 2 3"));
        assert!(!process_is_dead("123 (claude) T 1 2 3"));
    }
}
