use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, ErrorKind, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Context;
use fae_agent::{
    ExecutionStatus, PlanTarget, RequestId, SessionCallbackRecord, SessionChannelAccess,
    SessionConfig, SessionDelegatedExecution, SessionEnvironment, SessionExecutionSummary,
    SessionId, SessionLifecycle, SessionMetadata, SessionOrigin, SessionOwner, SessionStatus,
    SessionTurnCount, Timestamp, UserId, UserInfo, WorkspaceBinding,
    protocol::{ContextSummary, MemorySummary, SessionSummary},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{SessionMessage, SessionMessageRole, SessionRuntime};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionCatalogEntry {
    pub last_used_at: Timestamp,
    pub summary: SessionSummary,
    #[serde(default)]
    pub legacy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_pending: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<SessionOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_count: Option<SessionTurnCount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SessionOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_input_request_id: Option<RequestId>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub callbacks: HashMap<RequestId, SessionCallbackRecord>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub delegations: HashMap<RequestId, SessionDelegatedExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_channel: Option<SessionChannelAccess>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub run_receipts: HashMap<RequestId, SessionRunFact>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionRunFact {
    pub fingerprint: String,
    pub execution_id: fae_agent::ExecutionId,
    #[serde(default)]
    pub steered: bool,
}

impl SessionCatalogEntry {
    pub fn new(summary: SessionSummary, owner: SessionOwner, origin: SessionOrigin) -> Self {
        Self {
            last_used_at: summary.session_config.created_at.clone(),
            name_pending: Some(summary.session_config.name.trim().is_empty()),
            history_targets: vec![owner.id().into()],
            summary,
            legacy: false,
            owner: Some(owner),
            desc: None,
            turn_count: Some(SessionTurnCount {
                accepted: 0,
                exact: true,
            }),
            origin: Some(origin),
            latest_error_code: None,
            latest_input_request_id: None,
            callbacks: HashMap::new(),
            delegations: HashMap::new(),
            internal_channel: None,
            run_receipts: HashMap::new(),
        }
    }

    pub fn turns(&self) -> SessionTurnCount {
        self.turn_count.unwrap_or(SessionTurnCount {
            accepted: u64::from(self.summary.context.latest_execution.is_some()),
            exact: false,
        })
    }

    pub fn recover_interrupted(&mut self) {
        self.summary.active_execution = None;
        if let Some(execution) = &mut self.summary.context.latest_execution
            && !execution.status.is_terminal()
        {
            for record in self.callbacks.values_mut().filter(|record| {
                record.automatic_resume_attempt.as_ref() == Some(&execution.execution_id)
            }) {
                record.origin_succeeded = false;
            }
            execution.status = ExecutionStatus::Failed;
            self.latest_error_code = Some("service_interrupted".into());
        }
        for fact in self.delegations.values_mut() {
            if !fact.execution.status.is_terminal() {
                fact.execution.status = ExecutionStatus::Failed;
                fact.execution.ended_at = Some(Timestamp::now());
                fact.execution.outcome = Some(fae_agent::ExecutionOutcome::Failed {
                    error: fae_agent::protocol::ErrorInfo {
                        code: "service_interrupted".into(),
                        message: "The service restarted before the execution completed".into(),
                    },
                });
            }
        }
    }

    pub fn metadata(
        &self,
        owner: SessionOwner,
        online: bool,
        active_workspace: Option<String>,
    ) -> SessionMetadata {
        let config = &self.summary.session_config;
        let turns = self.turns();
        let latest_execution = self
            .summary
            .context
            .latest_execution
            .as_ref()
            .map(|latest| SessionExecutionSummary {
                execution_id: latest.execution_id.clone(),
                status: latest.status,
                started_at: latest.started_at.clone(),
                ended_at: latest.ended_at.clone(),
                error_code: self.latest_error_code.clone(),
            });
        let active_execution = latest_execution
            .as_ref()
            .filter(|execution| {
                self.summary.active_execution.as_ref() == Some(&execution.execution_id)
            })
            .cloned();
        let status = if config.lifecycle == SessionLifecycle::Archived {
            SessionStatus::Archived
        } else if active_execution.is_some() {
            SessionStatus::Running
        } else if turns.exact && turns.accepted == 0 {
            SessionStatus::New
        } else {
            SessionStatus::Waiting
        };
        SessionMetadata {
            session_id: config.session_id.clone(),
            owner,
            user_info: self.summary.user_info.clone(),
            target: (&config.target).into(),
            name: config.name.clone(),
            desc: self.desc.clone(),
            status,
            active_execution,
            latest_execution,
            online,
            turn_count: turns,
            created_at: config.created_at.clone(),
            updated_at: config.updated_at.clone(),
            last_used_at: self.last_used_at.clone(),
            environment: SessionEnvironment {
                origin: self.origin.unwrap_or_default(),
                workspace: config.workspace.root.clone(),
                options: config.options.clone(),
                active_workspace,
            },
        }
    }

    fn restore_name(&mut self, target: &str, history: &Path) -> anyhow::Result<()> {
        let config = &mut self.summary.session_config;
        if self.name_pending == Some(false) || !matches!(config.target, PlanTarget::Agent { .. }) {
            return Ok(());
        }
        // Older snapshots omitted false and used the Agent ID as the default name.
        if !config.name.trim().is_empty() && config.name != target {
            self.name_pending = Some(false);
            return Ok(());
        }
        let name = first_query_name(history)?;
        self.name_pending = Some(name.is_none());
        config.name = name.unwrap_or_default();
        Ok(())
    }
}

fn first_query_name(history: &Path) -> anyhow::Result<Option<String>> {
    let file = match fs::File::open(history) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for line in BufReader::new(file).lines() {
        if let Ok(message) = serde_json::from_str::<SessionMessage>(&line?)
            && message.role == SessionMessageRole::User
            && let Some(name) = name_from_query(&message.content)
        {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

pub fn name_from_query(query: &str) -> Option<String> {
    const MAX_COLUMNS: usize = 60;
    let mut width = 0;
    let mut name = String::new();
    'words: for word in query.split_whitespace() {
        let mut separator = usize::from(!name.is_empty());
        for grapheme in word.graphemes(true) {
            let columns = grapheme.width();
            if columns == 0 || grapheme.chars().any(char::is_control) {
                continue;
            }
            if width + separator + columns > MAX_COLUMNS {
                break 'words;
            }
            if separator != 0 {
                name.push(' ');
            }
            name.push_str(grapheme);
            width += separator + columns;
            separator = 0;
        }
    }
    (!name.is_empty()).then_some(name)
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
pub enum StoredSessionConfig {
    Snapshot(Box<SessionCatalogEntry>),
    Workspace(PathBuf),
}

impl StoredSessionConfig {
    pub fn workspace(&self) -> &Path {
        match self {
            Self::Snapshot(entry) => Path::new(&entry.summary.session_config.workspace.root),
            Self::Workspace(path) => path,
        }
    }
}

pub enum SessionCatalogMatch {
    Missing,
    Ambiguous,
    Found(Box<SessionCatalogEntry>),
}

pub struct SessionCatalog(Vec<SessionCatalogEntry>);

impl SessionRuntime {
    pub fn session_config_path(
        &self,
        target: &str,
        user: &str,
        id: &str,
    ) -> anyhow::Result<PathBuf> {
        Ok(self.session_path(target, user, id)?.with_extension("json"))
    }

    pub fn read_session_config(
        &self,
        target: &str,
        user: &str,
        id: &str,
    ) -> anyhow::Result<Option<StoredSessionConfig>> {
        let history = self.session_path(target, user, id)?;
        let mut stored = read_config(&history.with_extension("json"))?;
        if let Some(StoredSessionConfig::Snapshot(entry)) = stored.as_mut() {
            validate_identity(entry, user, id)?;
            entry.restore_name(target, &history)?;
            self.restore_callback_outcomes(entry, user, id)?;
        }
        Ok(stored)
    }

    fn restore_callback_outcomes(
        &self,
        entry: &mut SessionCatalogEntry,
        user: &str,
        id: &str,
    ) -> anyhow::Result<()> {
        let partitions = entry
            .callbacks
            .values()
            .filter(|record| {
                record.history_committed && !record.cleared && record.result.outcome.is_none()
            })
            .map(|record| record.caller_agent_id.clone())
            .collect::<std::collections::HashSet<_>>();
        for caller in partitions {
            let path = self.session_path(&caller, user, id)?;
            let file = match fs::File::open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for line in BufReader::new(file).lines() {
                if let Ok(message) = serde_json::from_str::<SessionMessage>(&line?)
                    && let Some(callback) = message.callback()
                    && let Some(record) = entry.callbacks.get_mut(&callback.callback_id)
                    && record.caller_agent_id == caller
                    && !record.cleared
                {
                    record.result.outcome = callback.outcome;
                }
            }
        }
        Ok(())
    }

    pub fn save_session_entry(
        &self,
        target: &str,
        user: &str,
        entry: &SessionCatalogEntry,
    ) -> anyhow::Result<()> {
        let id = entry.summary.session_config.session_id.as_str();
        anyhow::ensure!(
            entry.summary.user_info.user_id.as_str() == user,
            "Session user mismatch"
        );
        let path = self.session_config_path(target, user, id)?;
        write_snapshot(&path, entry)
    }

    pub fn session_catalog(&self, target: &str, user: &str) -> anyhow::Result<SessionCatalog> {
        let partition = self.session_config_path(target, user, "partition")?;
        let files = match fs::read_dir(partition.parent().unwrap()) {
            Ok(files) => files,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SessionCatalog(vec![]));
            }
            Err(error) => return Err(error.into()),
        };
        let mut partitions = HashMap::<SessionId, (SystemTime, Option<StoredSessionConfig>)>::new();
        for file in files {
            let file = file?;
            let path = file.path();
            let Some(ext @ ("json" | "jsonl")) = path.extension().and_then(|ext| ext.to_str())
            else {
                continue;
            };
            let Some(id) = path
                .file_stem()
                .and_then(|name| name.to_str())
                .and_then(|name| SessionId::new(name).ok())
            else {
                continue;
            };
            let metadata = match file.metadata() {
                Ok(metadata) if metadata.is_file() => metadata,
                Ok(_) => continue,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let modified = metadata.modified()?;
            let partition = partitions.entry(id).or_insert((modified, None));
            partition.0 = partition.0.max(modified);
            if ext == "json" {
                partition.1 = read_config(&path)?;
            }
        }
        let user_id = UserId::new(user)?;
        let mut sessions = Vec::with_capacity(partitions.len());
        for (id, (modified, stored)) in partitions {
            let mut entry = match stored {
                Some(StoredSessionConfig::Snapshot(mut entry)) => {
                    validate_identity(&entry, user, id.as_str())?;
                    entry.restore_name(target, &self.session_path(target, user, id.as_str())?)?;
                    *entry
                }
                legacy => {
                    let history = self.session_path(target, user, id.as_str())?;
                    let mut entry = legacy_entry(target, &user_id, id, modified, legacy.as_ref())?;
                    entry.restore_name(target, &history)?;
                    entry
                }
            };
            entry.recover_interrupted();
            sessions.push(entry);
        }
        Ok(SessionCatalog(sessions))
    }

    pub fn read_session_entry(
        &self,
        target: &str,
        user: &str,
        id: &str,
    ) -> anyhow::Result<Option<SessionCatalogEntry>> {
        let config = self.read_session_config(target, user, id)?;
        match config {
            Some(StoredSessionConfig::Snapshot(mut entry)) => {
                entry.recover_interrupted();
                return Ok(Some(*entry));
            }
            legacy => {
                let history = self.session_path(target, user, id)?;
                let mut modified = None;
                for path in [&history, &history.with_extension("json")] {
                    match fs::metadata(path) {
                        Ok(metadata) if metadata.is_file() => {
                            let time = metadata.modified()?;
                            modified =
                                Some(modified.map_or(time, |other: SystemTime| other.max(time)));
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                let Some(modified) = modified else {
                    return Ok(None);
                };
                let mut entry = legacy_entry(
                    target,
                    &UserId::new(user)?,
                    SessionId::new(id)?,
                    modified,
                    legacy.as_ref(),
                )?;
                entry.restore_name(target, &history)?;
                return Ok(Some(entry));
            }
        }
    }

    pub fn session_targets(&self) -> anyhow::Result<Vec<String>> {
        let files = match fs::read_dir(self.host_dir().join("session")) {
            Ok(files) => files,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut targets = Vec::new();
        for file in files {
            let file = file?;
            if file.file_type()?.is_dir()
                && let Ok(name) = file.file_name().into_string()
                && self.session_path(&name, "partition", "entry").is_ok()
            {
                targets.push(name);
            }
        }
        Ok(targets)
    }

    pub fn list_sessions(
        &self,
        target: &str,
        user: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<SessionCatalogEntry>> {
        Ok(self.session_catalog(target, user)?.list(limit))
    }

    pub fn session_users(&self, target: &str) -> anyhow::Result<Vec<UserId>> {
        let path = self.session_config_path(target, "partition", "entry")?;
        let target_dir = path
            .parent()
            .and_then(Path::parent)
            .expect("target partition");
        let entries = match fs::read_dir(target_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut users = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Ok(user) = entry.file_name().into_string()
                && let Ok(user) = UserId::new(user)
            {
                users.push(user);
            }
        }
        Ok(users)
    }

    pub fn session_state(
        &self,
        target: &str,
        user: &str,
        name: &str,
    ) -> anyhow::Result<SessionCatalogMatch> {
        Ok(self.session_catalog(target, user)?.state(name))
    }

    /// Called with the server lock held, before any session writes can begin.
    pub fn migrate_session_catalog(&self) -> anyhow::Result<()> {
        let root = self.host_dir().join("session-catalog");
        if !root.try_exists()? {
            return Ok(());
        }
        anyhow::ensure!(
            fs::symlink_metadata(&root)?.is_dir(),
            "Invalid session catalog directory"
        );
        for (target, target_path) in children(&root, true)? {
            for (user, user_path) in children(&target_path, true)? {
                for (_, scope_path) in children(&user_path, true)? {
                    for (filename, path) in children(&scope_path, false)? {
                        let id = filename
                            .strip_suffix(".json")
                            .context("Invalid session catalog filename")?;
                        let mut entry: SessionCatalogEntry =
                            serde_json::from_reader(BufReader::new(fs::File::open(&path)?))
                                .with_context(|| {
                                    format!("Read session catalog entry {}", path.display())
                                })?;
                        validate_identity(&entry, &user, id)?;
                        let dest = self.session_config_path(&target, &user, id)?;
                        let replace = match read_config(&dest)? {
                            Some(StoredSessionConfig::Snapshot(existing)) => {
                                validate_identity(&existing, &user, id)?;
                                time_key(&entry.last_used_at) > time_key(&existing.last_used_at)
                            }
                            _ => true,
                        };
                        if replace {
                            entry.summary.session_config.workspace.project_files.clear();
                            write_snapshot(&dest, &entry)?;
                        }
                        fs::remove_file(path)?;
                    }
                    fs::remove_dir(scope_path)?;
                }
                fs::remove_dir(user_path)?;
            }
            fs::remove_dir(target_path)?;
        }
        fs::remove_dir(root)?;
        Ok(())
    }
}

fn children(dir: &Path, directories: bool) -> anyhow::Result<Vec<(String, PathBuf)>> {
    fs::read_dir(dir)?
        .map(|entry| {
            let entry = entry?;
            let kind = entry.file_type()?;
            anyhow::ensure!(
                if directories {
                    kind.is_dir()
                } else {
                    kind.is_file()
                },
                "Unexpected entry in old session catalog: {}",
                entry.path().display()
            );
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Invalid session catalog path"))?;
            Ok((name, entry.path()))
        })
        .collect()
}

fn validate_identity(entry: &SessionCatalogEntry, user: &str, id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        entry.summary.user_info.user_id.as_str() == user
            && entry.summary.session_config.session_id.as_str() == id,
        "Stored session identity mismatch for {user}/{id}"
    );
    Ok(())
}

fn read_config(path: &Path) -> anyhow::Result<Option<StoredSessionConfig>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(Some(
        serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("Read session configuration {}", path.display()))?,
    ))
}

pub(crate) fn write_snapshot(path: &Path, entry: &SessionCatalogEntry) -> anyhow::Result<()> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    let mut snapshot = entry.clone();
    for callback in snapshot
        .callbacks
        .values_mut()
        .filter(|record| record.history_committed)
    {
        callback.result.outcome = None;
    }
    serde_json::to_writer(&mut file, &snapshot)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn legacy_entry(
    target: &str,
    user: &UserId,
    id: SessionId,
    modified: SystemTime,
    stored: Option<&StoredSessionConfig>,
) -> anyhow::Result<SessionCatalogEntry> {
    let time = Timestamp::from_utc(modified.into())?;
    Ok(SessionCatalogEntry {
        legacy: true,
        name_pending: None,
        history_targets: vec![],
        owner: None,
        desc: None,
        turn_count: None,
        origin: None,
        latest_error_code: None,
        latest_input_request_id: None,
        callbacks: HashMap::new(),
        delegations: HashMap::new(),
        internal_channel: None,
        run_receipts: HashMap::new(),
        last_used_at: time.clone(),
        summary: SessionSummary {
            user_info: UserInfo {
                user_id: user.clone(),
                name: None,
            },
            session_config: SessionConfig {
                session_id: id,
                name: String::new(),
                lifecycle: SessionLifecycle::Open,
                created_at: time.clone(),
                updated_at: time,
                target: PlanTarget::Agent {
                    agent_id: target.into(),
                },
                workspace: WorkspaceBinding {
                    root: stored
                        .map(|config| config.workspace().to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    project_files: vec![],
                },
                options: Default::default(),
                channels: vec![],
                plan_file_dir: None,
            },
            context: ContextSummary {
                memory: MemorySummary {
                    history_loaded: false,
                    history_offset: 0,
                    history_count: 0,
                    user_memories_loaded: false,
                    user_memory_count: 0,
                    project_files_loaded: false,
                },
                latest_execution: None,
            },
            active_execution: None,
        },
    })
}

fn time_key(time: &Timestamp) -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339(time.as_str()).expect("validated timestamp")
}

impl SessionCatalog {
    pub fn into_entries(self) -> Vec<SessionCatalogEntry> {
        self.0
    }

    pub fn list(mut self, limit: usize) -> Vec<SessionCatalogEntry> {
        self.0.sort_by_cached_key(|entry| {
            // RFC3339 strings can have different fractional precision.
            (
                std::cmp::Reverse(time_key(&entry.last_used_at)),
                entry.summary.session_config.session_id.clone(),
            )
        });
        self.0.truncate(limit);
        self.0
    }

    pub fn state(self, name: &str) -> SessionCatalogMatch {
        use SessionCatalogMatch::*;
        let mut matched = None;
        for entry in self.0 {
            let config = &entry.summary.session_config;
            // A listed ID always resolves, even if another session has that name.
            if config.session_id.as_str() == name {
                return Found(Box::new(entry));
            }
            if config.name == name {
                matched = Some(if matched.is_none() {
                    Found(Box::new(entry))
                } else {
                    Ambiguous
                });
            }
        }
        matched.unwrap_or(Missing)
    }
}
