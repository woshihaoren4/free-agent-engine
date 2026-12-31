use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
};

mod callbacks;

use fae_agent::{protocol::*, *};

use crate::{
    Engine,
    engine_rt::session_catalog::{SessionCatalogEntry, write_snapshot},
};

#[derive(Debug)]
struct ActiveExecution {
    ctx: Ctx,
    usage: Arc<ExecutionUsageCollector>,
    pending_cleanup: HashSet<InvocationId>,
    resources: HashSet<RequestId>,
    mailbox: VecDeque<QueuedInput>,
    candidate: Option<ExecutionOutcome>,
    cancel_reason: Option<String>,
    initial_input: Option<RequestId>,
    callback_continuation: bool,
    callback_claims: HashMap<RequestId, InvocationId>,
    closing_invocations: HashSet<InvocationId>,
}

#[derive(Debug)]
struct TerminalMetrics {
    id: ExecutionId,
    usage: Option<ExecutionUsage>,
    context_valid: bool,
}

#[derive(Debug)]
struct State {
    data: ContextData,
    persisted: Option<PersistedSession>,
    active: Option<ActiveExecution>,
    reservation: Option<(String, SessionOperation)>,
    revision: u64,
    terminal_metrics: Option<TerminalMetrics>,
    history_loaded: bool,
    user_memories_loaded: bool,
    project_files_loaded: bool,
}

#[derive(Debug)]
struct PersistedSession {
    path: PathBuf,
    entry: SessionCatalogEntry,
    pending: bool,
}

impl PersistedSession {
    fn write(&self, entry: &SessionCatalogEntry) -> ControlResult<()> {
        write_snapshot(&self.path, entry)
            .map_err(|error| SessionControlError::Storage(format!("{error:#}")))
    }

    fn retry(&mut self) -> ControlResult<()> {
        if self.pending {
            self.write(&self.entry)?;
            self.pending = false;
        }
        Ok(())
    }
}

/// Serializes Session commits and execution transitions. Plan work runs outside the lock.
pub struct SessionCoordinator {
    engine: Mutex<Engine>,
    state: Mutex<State>,
    events: SessionEvents,
    weak: std::sync::Weak<Self>,
    source: Mutex<Option<Arc<dyn SessionDataSource>>>,
}

impl std::fmt::Debug for SessionCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionCoordinator")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// Local host delivery must retain cleanup and terminal facts even during an output burst.
#[derive(Debug, Default)]
struct SessionEvents(Mutex<Vec<tokio::sync::mpsc::UnboundedSender<SessionControlEvent>>>);

impl SessionEvents {
    fn send(&self, event: SessionControlEvent) -> std::result::Result<(), ()> {
        self.0
            .lock()
            .unwrap()
            .retain(|sender| sender.send(event.clone()).is_ok());
        Ok(())
    }

    fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<SessionControlEvent> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.0.lock().unwrap().push(sender);
        receiver
    }
}

impl SessionCoordinator {
    pub fn bind_snapshot(&self, path: PathBuf, mut entry: SessionCatalogEntry) {
        let mut state = self.state.lock().unwrap();
        entry.recover_interrupted();
        state.persisted = Some(PersistedSession {
            path,
            entry,
            pending: false,
        });
    }

    pub fn catalog_entry(&self) -> Option<(SessionCatalogEntry, Option<String>)> {
        let state = self.state.lock().unwrap();
        let mut entry = state.persisted.as_ref()?.entry.clone();
        entry.summary = Self::summary(&state);
        entry.summary.session_config.workspace.project_files.clear();
        let active_workspace = state
            .active
            .as_ref()
            .and(state.data.latest_execution_view.as_ref())
            .map(|view| view.effective.workspace.clone());
        Some((entry, active_workspace))
    }

    pub fn retry_snapshot(&self) -> ControlResult<()> {
        if let Some(persisted) = self.state.lock().unwrap().persisted.as_mut() {
            persisted.retry()?;
        }
        Ok(())
    }

    pub fn record_use(&self) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        let summary = Self::summary(&state);
        Self::persist(&mut state, summary, |_| {})
    }

    fn persist(
        state: &mut State,
        mut summary: SessionSummary,
        change: impl FnOnce(&mut SessionCatalogEntry),
    ) -> ControlResult<()> {
        if let Some(persisted) = &mut state.persisted {
            persisted.retry()?;
            let mut entry = persisted.entry.clone();
            summary.session_config.workspace.project_files.clear();
            entry.summary = summary;
            entry.last_used_at = Timestamp::now();
            entry.legacy = false;
            change(&mut entry);
            persisted.write(&entry)?;
            persisted.entry = entry;
        }
        Ok(())
    }

    fn persist_config(
        state: &mut State,
        config: &SessionConfig,
        change: impl FnOnce(&mut SessionCatalogEntry),
    ) -> ControlResult<()> {
        let mut summary = Self::summary(state);
        summary.session_config = config.clone();
        Self::persist(state, summary, change)
    }

    fn apply_metadata(
        state: &mut State,
        mut config: SessionConfig,
        update: SessionMetadataUpdate,
        change: impl FnOnce(&mut SessionCatalogEntry),
    ) -> ControlResult<()> {
        if update
            .desc
            .as_ref()
            .and_then(Option::as_deref)
            .is_some_and(|desc| desc.trim().is_empty())
        {
            return Err(SessionControlError::Invalid(
                "desc must be nonempty or null".into(),
            ));
        }
        let renamed = update.name.is_some();
        if let Some(name) = update.name {
            config.name = name;
        }
        if update.archive {
            config.lifecycle = SessionLifecycle::Archived;
        }
        config.updated_at = Timestamp::now();
        Self::persist_config(state, &config, |entry| {
            if let Some(desc) = update.desc {
                entry.desc = desc;
            }
            if renamed {
                entry.name_pending = Some(false);
            }
            change(entry);
        })?;
        state.data.session_config = config;
        state.revision += 1;
        Ok(())
    }

    fn summary(state: &State) -> SessionSummary {
        let data = &state.data;
        let latest = data.latest_execution_view.as_ref();
        SessionSummary {
            user_info: data.user_info.clone(),
            session_config: data.session_config.clone(),
            context: ContextSummary {
                memory: MemorySummary {
                    history_loaded: state.history_loaded,
                    history_offset: data.memory_view.history_offset,
                    history_count: data.memory_view.history.len(),
                    user_memories_loaded: state.user_memories_loaded,
                    user_memory_count: data.memory_view.user_memories.len(),
                    project_files_loaded: state.project_files_loaded,
                },
                latest_execution: latest.map(Self::execution_summary).or_else(|| {
                    state
                        .persisted
                        .as_ref()?
                        .entry
                        .summary
                        .context
                        .latest_execution
                        .clone()
                }),
            },
            active_execution: state
                .active
                .as_ref()
                .and(latest)
                .map(|view| view.execution_id.clone()),
        }
    }

    fn execution_summary(view: &ExecutionView) -> ExecutionSummary {
        ExecutionSummary {
            execution_id: view.execution_id.clone(),
            status: view.status,
            started_at: view.started_at.clone(),
            ended_at: view.ended_at.clone(),
        }
    }

    /// Bind a plan document to the execution that created it. A failed save
    /// leaves the live configuration intact.
    pub fn save_plan_file_dir(&self, id: &ExecutionId, directory: String) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        anyhow::ensure!(
            state
                .active
                .as_ref()
                .is_some_and(|active| active.cancel_reason.is_none())
                && state
                    .data
                    .latest_execution_view
                    .as_ref()
                    .is_some_and(|view| {
                        &view.execution_id == id
                            && view.effective.options.mode == Some(fae_agent::AgentMode::Plan)
                    }),
            "plan document creation requires the active Plan execution"
        );
        let mut config = state.data.session_config.clone();
        anyhow::ensure!(
            config
                .plan_file_dir
                .as_deref()
                .is_none_or(|dir| dir.trim().is_empty()),
            "this session already has a plan document"
        );
        config.plan_file_dir = Some(directory);
        config.updated_at = Timestamp::now();
        Self::persist_config(&mut state, &config, |_| {})?;
        state.data.session_config = config.clone();
        state.revision += 1;
        let _ = self.events.send(SessionControlEvent::ConfigUpdated(config));
        Ok(())
    }

    pub fn new(engine: Engine, data: ContextData) -> ControlResult<Arc<Self>> {
        if data
            .latest_execution_view
            .as_ref()
            .is_some_and(|v| !v.status.is_terminal())
        {
            return Err(SessionControlError::Invalid(
                "a snapshot cannot restore an active execution".into(),
            ));
        }
        if !std::path::Path::new(&data.session_config.workspace.root).is_absolute() {
            return Err(SessionControlError::Invalid(
                "workspace must be absolute".into(),
            ));
        }
        Ok(Arc::new_cyclic(|weak| Self {
            engine: Mutex::new(engine),
            state: Mutex::new(State {
                data,
                persisted: None,
                active: None,
                reservation: None,
                revision: 0,
                terminal_metrics: None,
                history_loaded: false,
                user_memories_loaded: false,
                project_files_loaded: false,
            }),
            events: SessionEvents::default(),
            weak: weak.clone(),
            source: Mutex::new(None),
        }))
    }

    pub fn handle(self: &Arc<Self>) -> SessionHandle {
        SessionHandle(self.clone())
    }

    pub fn terminal_metrics(&self, id: &ExecutionId) -> Option<(Option<ExecutionUsage>, bool)> {
        self.state
            .lock()
            .unwrap()
            .terminal_metrics
            .as_ref()
            .filter(|metrics| &metrics.id == id)
            .map(|metrics| (metrics.usage, metrics.context_valid))
    }

    pub fn set_data_source(&self, source: Arc<dyn SessionDataSource>) {
        *self.source.lock().unwrap() = Some(source);
    }

    /// Changes only the Engine used by the next preparation; active Ctx pins its Engine.
    pub fn replace_engine(&self, engine: Engine) -> ControlResult<()> {
        let state = self.state.lock().unwrap();
        Self::idle(&state)?;
        *self.engine.lock().unwrap() = engine;
        Ok(())
    }

    fn conflict(message: &str) -> SessionControlError {
        SessionControlError::Conflict(message.into())
    }

    fn idle(state: &State) -> ControlResult<()> {
        if state.active.is_some() || state.reservation.is_some() {
            return Err(Self::conflict("session is busy"));
        }
        if state.data.session_config.lifecycle != SessionLifecycle::Open {
            return Err(Self::conflict("session is archived"));
        }
        Ok(())
    }

    fn reserved(state: &State, token: &str, operation: SessionOperation) -> ControlResult<()> {
        if state
            .reservation
            .as_ref()
            .is_some_and(|(id, op)| id == token && *op == operation)
        {
            Ok(())
        } else {
            Err(Self::conflict("host operation reservation does not match"))
        }
    }

    fn default_partition(state: &State, partition: &ConversationPartition) -> bool {
        let target = match &state.data.session_config.target {
            PlanTarget::Agent { agent_id } => agent_id,
            PlanTarget::Workflow { workflow_id } => workflow_id,
            PlanTarget::PluginPlan { plan_id, .. } => plan_id,
        };
        partition.target_id == *target
            && partition.user_id == state.data.user_info.user_id.as_str()
            && partition.session_id == state.data.session_config.session_id
    }

    fn view<'a>(state: &'a mut State, id: &ExecutionId) -> ControlResult<&'a mut ExecutionView> {
        state
            .data
            .latest_execution_view
            .as_mut()
            .filter(|v| &v.execution_id == id)
            .ok_or_else(|| SessionControlError::NotFound("execution is no longer retained".into()))
    }

    fn publish(&self, state: &State) {
        if let Some(view) = &state.data.latest_execution_view {
            let _ = self
                .events
                .send(SessionControlEvent::StateChanged(view.clone()));
        }
    }

    fn commit_if_clean(&self, state: &mut State) {
        let Some(active) = &state.active else { return };
        if !active.pending_cleanup.is_empty()
            || !active.resources.is_empty()
            || active.candidate.is_none()
        {
            return;
        }
        let mut active = state.active.take().unwrap();
        let outcome = if let Some(reason) = active.cancel_reason.take() {
            ExecutionOutcome::Cancelled { reason }
        } else {
            active.candidate.take().unwrap()
        };
        let view = state.data.latest_execution_view.as_mut().unwrap();
        state.terminal_metrics = Some(TerminalMetrics {
            id: view.execution_id.clone(),
            usage: active.usage.freeze(),
            context_valid: true,
        });
        let now = Timestamp::now();
        for record in &mut view.inputs {
            if record.status == InputStatus::Queued {
                record.status = InputStatus::NotApplied;
                record.reason = Some("execution closed before input was applied".into());
                record.processed_at = Some(now.clone());
                let _ = self
                    .events
                    .send(SessionControlEvent::InputProcessed(record.clone()));
            }
        }
        view.status = match &outcome {
            ExecutionOutcome::Succeeded { .. } => ExecutionStatus::Succeeded,
            ExecutionOutcome::Failed { .. } => ExecutionStatus::Failed,
            ExecutionOutcome::Cancelled { .. } => ExecutionStatus::Cancelled,
        };
        view.ended_at = Some(now.clone());
        view.outcome = Some(outcome.clone());
        let terminal = view.clone();
        state.data.session_config.updated_at = now;
        let mut summary = Self::summary(state);
        if let Some(persisted) = &mut state.persisted {
            summary.session_config.workspace.project_files.clear();
            persisted.entry.summary = summary;
            persisted.entry.last_used_at = state.data.session_config.updated_at.clone();
            persisted.entry.latest_error_code = match &outcome {
                ExecutionOutcome::Failed { error } => Some(error.code.clone()),
                ExecutionOutcome::Cancelled { .. } => Some("cancelled".into()),
                ExecutionOutcome::Succeeded { .. } => None,
            };
            callbacks::commit_terminal(
                &mut persisted.entry,
                &active,
                &terminal,
                state
                    .terminal_metrics
                    .as_ref()
                    .and_then(|metrics| metrics.usage),
            );
            persisted.pending = true;
            if let Err(error) = persisted.retry() {
                eprintln!("save session terminal state: {error}");
            }
        }
        self.publish(state);
        let _ = self.events.send(SessionControlEvent::Finished {
            execution_id: state
                .data
                .latest_execution_view
                .as_ref()
                .unwrap()
                .execution_id
                .clone(),
            outcome,
        });
    }
}

#[async_trait::async_trait]
impl SessionControl for SessionCoordinator {
    fn key(&self) -> SessionKey {
        let state = self.state.lock().unwrap();
        SessionKey {
            user_id: state.data.user_info.user_id.clone(),
            session_id: state.data.session_config.session_id.clone(),
        }
    }

    fn read_context(&self) -> ContextData {
        self.state.lock().unwrap().data.clone()
    }

    async fn export_stored_context(&self) -> ControlResult<ContextData> {
        let source = self.source.lock().unwrap().clone().ok_or_else(|| {
            SessionControlError::Invalid("session storage source is not configured".into())
        })?;
        self.export_context(source.as_ref()).await
    }

    async fn export_context(&self, source: &dyn SessionDataSource) -> ControlResult<ContextData> {
        loop {
            let (data, revision) = {
                let state = self.state.lock().unwrap();
                if state.reservation.is_some() {
                    return Err(Self::conflict("session has a pending host operation"));
                }
                (state.data.clone(), state.revision)
            };
            let stored = source.read(&data).await?;
            let mut state = self.state.lock().unwrap();
            if state.revision != revision || state.reservation.is_some() {
                continue;
            }
            state.data.memory_view.history = stored.history;
            state.data.memory_view.history_offset = 0;
            state.data.memory_view.user_memories = stored.user_memories;
            state.data.session_config.workspace.project_files = stored.project_files;
            state.history_loaded = true;
            state.user_memories_loaded = true;
            state.project_files_loaded = true;
            state.revision += 1;
            return Ok(state.data.clone());
        }
    }

    fn reserve(&self, operation: SessionOperation) -> ControlResult<String> {
        let mut state = self.state.lock().unwrap();
        if operation == SessionOperation::Clear {
            if state.active.is_some() || state.reservation.is_some() {
                return Err(Self::conflict("session is busy"));
            }
        } else {
            Self::idle(&state)?;
        }
        if let Some(persisted) = &mut state.persisted {
            persisted.retry()?;
        }
        let token = wd_tools::uuid::v4();
        state.reservation = Some((token.clone(), operation));
        Ok(token)
    }

    fn release(&self, reservation: &str) {
        let mut state = self.state.lock().unwrap();
        if state
            .reservation
            .as_ref()
            .is_some_and(|(id, _)| id == reservation)
        {
            state.reservation = None;
        }
    }

    fn commit_config(
        &self,
        token: &str,
        update: ConfigUpdateRequest,
    ) -> ControlResult<SessionConfig> {
        self.commit_config_with_metadata(token, update, SessionMetadataUpdate::default())
    }

    fn commit_config_with_metadata(
        &self,
        token: &str,
        update: ConfigUpdateRequest,
        metadata: SessionMetadataUpdate,
    ) -> ControlResult<SessionConfig> {
        let mut state = self.state.lock().unwrap();
        Self::reserved(&state, token, SessionOperation::Configure)?;
        if let Some(workspace) = &update.workspace {
            if !std::path::Path::new(workspace).is_absolute() {
                return Err(SessionControlError::Invalid(
                    "workspace must be absolute".into(),
                ));
            }
        }
        if update
            .target
            .as_ref()
            .is_some_and(|target| target != &state.data.session_config.target)
            && state
                .data
                .session_config
                .channels
                .iter()
                .any(|v| matches!(v, ChannelBinding::Lark { .. }))
        {
            return Err(Self::conflict("Lark session target is immutable"));
        }
        let mut config = state.data.session_config.clone();
        let target_changed = update.target.is_some_and(|target| {
            let changed = target != config.target;
            config.target = target;
            changed
        });
        let workspace_provided = update.workspace.is_some();
        let workspace_changed = update.workspace.is_some_and(|workspace| {
            let changed = workspace != config.workspace.root;
            config.workspace.root = workspace;
            config.workspace.project_files.clear();
            changed
        });
        if target_changed || workspace_changed {
            config.plan_file_dir = None;
        }
        if let Some(options) = update.options {
            config.options = options;
        }
        let metadata = SessionMetadataUpdate {
            name: metadata.name.or(update.name),
            ..metadata
        };
        Self::apply_metadata(&mut state, config, metadata, |_| {})?;
        if target_changed || workspace_changed {
            if let Some(metrics) = &mut state.terminal_metrics {
                metrics.context_valid = false;
            }
        }
        if target_changed {
            state.data.memory_view.history.clear();
            state.data.memory_view.history_offset = 0;
            state.data.memory_view.summary = None;
            state.history_loaded = false;
        }
        if workspace_provided {
            state.project_files_loaded = false;
        }
        state.reservation = None;
        let config = state.data.session_config.clone();
        let _ = self
            .events
            .send(SessionControlEvent::ConfigUpdated(config.clone()));
        Ok(config)
    }

    fn commit_clear(&self, token: &str) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        Self::reserved(&state, token, SessionOperation::Clear)?;
        let summary = Self::summary(&state);
        Self::persist(&mut state, summary, callbacks::clear_callbacks)?;
        if let Some(metrics) = &mut state.terminal_metrics {
            metrics.context_valid = false;
        }
        state.data.memory_view.history.clear();
        state.data.memory_view.history_offset = 0;
        state.data.memory_view.summary = None;
        state.history_loaded = true;
        state.reservation = None;
        state.revision += 1;
        Ok(())
    }

    fn archive(&self) -> ControlResult<SessionConfig> {
        self.update_metadata(SessionMetadataUpdate {
            archive: true,
            ..Default::default()
        })?;
        Ok(self.read_summary().session_config)
    }

    fn update_metadata(&self, update: SessionMetadataUpdate) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        let config = state.data.session_config.clone();
        if config.lifecycle == SessionLifecycle::Archived {
            if update.archive && update.name.is_none() && update.desc.is_none() {
                return Ok(());
            }
            return Err(Self::conflict("session is archived"));
        }
        if update.archive {
            Self::idle(&state)?;
        } else if state.reservation.is_some() {
            return Err(Self::conflict("session is busy"));
        }
        Self::apply_metadata(&mut state, config, update, |_| {})?;
        let _ = self.events.send(SessionControlEvent::ConfigUpdated(
            state.data.session_config.clone(),
        ));
        Ok(())
    }

    fn read_summary(&self) -> SessionSummary {
        Self::summary(&self.state.lock().unwrap())
    }

    fn execution(&self, expected: Option<&ExecutionId>) -> ControlResult<ExecutionView> {
        let state = self.state.lock().unwrap();
        state
            .data
            .latest_execution_view
            .as_ref()
            .filter(|v| expected.is_none_or(|id| id == &v.execution_id))
            .cloned()
            .or_else(|| {
                let expected = expected?;
                state
                    .persisted
                    .as_ref()?
                    .entry
                    .delegations
                    .values()
                    .find(|fact| &fact.execution.execution_id == expected)
                    .map(|fact| fact.execution.clone())
            })
            .ok_or_else(|| SessionControlError::NotFound("execution is no longer retained".into()))
    }

    fn prepare(&self, settings: ExecutionSettings) -> ControlResult<ExecutionHandle> {
        self.prepare_with_environment(settings, ExecutionEnvironment::default())
    }

    fn prepare_with_environment(
        &self,
        settings: ExecutionSettings,
        environment: ExecutionEnvironment,
    ) -> ControlResult<ExecutionHandle> {
        self.prepare_admission(settings, environment, None)
    }

    fn prepare_admission(
        &self,
        settings: ExecutionSettings,
        environment: ExecutionEnvironment,
        admission: Option<SessionAdmission>,
    ) -> ControlResult<ExecutionHandle> {
        let mut state = self.state.lock().unwrap();
        let callback_continuation = admission
            .as_ref()
            .is_some_and(|admission| admission.callback_continuation);
        Self::idle(&state)?;
        if !std::path::Path::new(&settings.workspace).is_absolute() {
            return Err(SessionControlError::Invalid(
                "workspace must be absolute".into(),
            ));
        }
        let execution_id = ExecutionId::new(wd_tools::uuid::v4()).unwrap();
        let invocation_id = InvocationId::new(wd_tools::uuid::v4()).unwrap();
        let session = SessionHandle(self.weak.upgrade().unwrap());
        let mut scope = ContextScope::root(state.data.user_info.user_id.to_string());
        let usage = Arc::<ExecutionUsageCollector>::default();
        let channel = environment
            .session_tools
            .as_ref()
            .and_then(|context| context.channel.clone());
        scope.workspace = Some(settings.workspace.clone().into());
        scope.execution_origin = environment.origin;
        scope.session_tools = environment.session_tools;
        scope.timer_execution = environment.timer;
        scope.session_desc = admission
            .as_ref()
            .and_then(|admission| admission.desc.clone())
            .or_else(|| state.persisted.as_ref()?.entry.desc.clone());
        scope.execution = Some(ExecutionBinding {
            session: session.clone(),
            execution_id: execution_id.clone(),
            invocation_id: invocation_id.clone(),
            parent_invocation_id: None,
            definitions: Arc::default(),
            usage: usage.clone(),
        });
        let (agent_id, workflow_id) = match &settings.target {
            PlanTarget::Agent { agent_id } => (Some(agent_id.clone()), None),
            PlanTarget::Workflow { workflow_id } => (None, Some(workflow_id.clone())),
            PlanTarget::PluginPlan { .. } => (None, None),
        };
        scope.agent_id = agent_id.clone();
        scope.workflow_id = workflow_id.clone();
        let ctx = self
            .engine
            .lock()
            .unwrap()
            .ctx_with_scope(scope)
            .map_err(|e| SessionControlError::Invalid(e.to_string()))?;
        let now = Timestamp::now();
        let initial_input = admission
            .as_ref()
            .and_then(|admission| admission.request_id.clone());
        let view = ExecutionView {
            execution_id: execution_id.clone(),
            target: settings.target.clone(),
            effective: settings,
            status: ExecutionStatus::Preparing,
            invocations: vec![InvocationView {
                invocation_id: invocation_id.clone(),
                parent_invocation_id: None,
                kind: InvocationKind::Plan,
                plan_id: PlanInstanceId::new(wd_tools::uuid::v4()).unwrap(),
                task_id: None,
                runtime_id: None,
                agent_id,
                workflow_id,
                node_id: None,
                model: None,
                status: InvocationStatus::Preparing,
            }],
            started_at: None,
            ended_at: None,
            outcome: None,
            inputs: initial_input
                .iter()
                .map(|request_id| InputRecord {
                    request_id: request_id.clone(),
                    execution_id: execution_id.clone(),
                    status: InputStatus::Queued,
                    reason: None,
                    received_at: now.clone(),
                    processed_at: None,
                })
                .collect(),
        };
        if let Some(admission) = admission {
            let mut summary = Self::summary(&state);
            let turns = state.persisted.as_ref().map(|persisted| {
                let mut turns = persisted.entry.turns();
                turns.accepted = turns
                    .accepted
                    .saturating_add(u64::from(!callback_continuation));
                turns
            });
            summary.active_execution = Some(execution_id.clone());
            summary.context.latest_execution = Some(Self::execution_summary(&view));
            let config = &mut summary.session_config;
            config.updated_at = now;
            let title = admission.title.or_else(|| {
                state
                    .persisted
                    .as_ref()
                    .is_some_and(|persisted| persisted.entry.name_pending == Some(true))
                    .then_some(admission.automatic_name)
                    .flatten()
            });
            let renamed = title.is_some();
            if let Some(title) = title {
                config.name = title;
            }
            let config = config.clone();
            let target = view.target.definition_id();
            let commit = Self::persist(&mut state, summary, |entry| {
                entry.turn_count = turns;
                entry.latest_error_code = None;
                entry.latest_input_request_id = initial_input.clone();
                if let (Some(request_id), Some(fingerprint)) =
                    (&initial_input, admission.run_fingerprint)
                {
                    entry.run_receipts.insert(
                        request_id.clone(),
                        crate::SessionRunFact {
                            fingerprint,
                            execution_id: execution_id.clone(),
                            steered: false,
                        },
                    );
                }
                if callback_continuation {
                    for record in entry.callbacks.values_mut().filter(|record| {
                        record.may_resume()
                            && record.workspace == view.effective.workspace
                            && record.channel == channel
                    }) {
                        record.automatic_resume_attempt = Some(execution_id.clone());
                    }
                }
                if let (Some(callback_id), Some(request_id)) =
                    (admission.delegation, &initial_input)
                {
                    entry.delegations.insert(
                        request_id.clone(),
                        SessionDelegatedExecution {
                            callback_id,
                            execution: view.clone(),
                            service_id: admission.delegation_service,
                            acknowledged: false,
                            usage: None,
                        },
                    );
                }
                if renamed {
                    entry.name_pending = Some(false);
                }
                if let Some(desc) = admission.desc {
                    entry.desc = Some(desc);
                }
                if !entry.history_targets.iter().any(|id| id == target) {
                    entry.history_targets.push(target.to_owned());
                }
            });
            if let Err(error) = commit {
                if matches!(view.target, PlanTarget::Agent { .. }) {
                    return Err(error);
                }
                eprintln!("save execution admission: {error}");
            }
            state.data.session_config = config;
            if renamed {
                let _ = self.events.send(SessionControlEvent::ConfigUpdated(
                    state.data.session_config.clone(),
                ));
            }
        }
        state.data.latest_execution_view = Some(view);
        state.active = Some(ActiveExecution {
            ctx: ctx.clone(),
            usage,
            pending_cleanup: HashSet::from([invocation_id.clone()]),
            resources: HashSet::new(),
            mailbox: VecDeque::new(),
            candidate: None,
            cancel_reason: None,
            initial_input,
            callback_continuation,
            callback_claims: HashMap::new(),
            closing_invocations: HashSet::new(),
        });
        state.terminal_metrics = None;
        self.publish(&state);
        Ok(ExecutionHandle {
            session,
            execution_id,
            invocation_id,
            ctx,
        })
    }

    fn running(&self, id: &ExecutionId) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        let view = Self::view(&mut state, id)?;
        if view.status == ExecutionStatus::Stopping {
            return Err(Self::conflict("execution was stopped during preparation"));
        }
        if view.status != ExecutionStatus::Preparing {
            return Err(Self::conflict("execution is not preparing"));
        }
        view.status = ExecutionStatus::Running;
        view.started_at = Some(Timestamp::now());
        self.publish(&state);
        Ok(())
    }

    fn steer(
        &self,
        id: &ExecutionId,
        request_id: RequestId,
        content: protocol::Content,
    ) -> ControlResult<InputRecord> {
        self.steer_with_metadata(
            id,
            request_id,
            content,
            SessionMetadataUpdate::default(),
            None,
        )
    }

    fn steer_with_metadata(
        &self,
        id: &ExecutionId,
        request_id: RequestId,
        content: protocol::Content,
        metadata: SessionMetadataUpdate,
        run_fingerprint: Option<String>,
    ) -> ControlResult<InputRecord> {
        if content.is_empty()
            || content.iter().any(|block| match block {
                ContentBlock::Text { .. } => false,
                ContentBlock::Resource { resource } => {
                    !resource.media_type.starts_with("image/") || resource.uri.is_empty()
                }
                ContentBlock::Json { .. } => true,
            })
            || !content.iter().any(|block| match block {
                ContentBlock::Text { text } => !text.trim().is_empty(),
                ContentBlock::Resource { .. } => true,
                ContentBlock::Json { .. } => false,
            })
        {
            return Err(SessionControlError::Invalid(
                "Agent input requires nonempty text or image resources".into(),
            ));
        }
        let mut state = self.state.lock().unwrap();
        let view = Self::view(&mut state, id)?;
        if !matches!(
            view.status,
            ExecutionStatus::Running | ExecutionStatus::Waiting
        ) || !matches!(view.target, PlanTarget::Agent { .. })
        {
            return Err(Self::conflict("execution does not accept input"));
        }
        if let Some(record) = view.inputs.iter().find(|r| r.request_id == request_id) {
            return Ok(record.clone());
        }
        let has_receipt = run_fingerprint.is_some();
        let store_receipt = |entry: &mut SessionCatalogEntry| {
            if let Some(fingerprint) = run_fingerprint {
                entry.run_receipts.insert(
                    request_id.clone(),
                    crate::SessionRunFact {
                        fingerprint,
                        execution_id: id.clone(),
                        steered: true,
                    },
                );
            }
        };
        if metadata.name.is_some() || metadata.desc.is_some() {
            let config = state.data.session_config.clone();
            Self::apply_metadata(&mut state, config, metadata, store_receipt)?;
            let _ = self.events.send(SessionControlEvent::ConfigUpdated(
                state.data.session_config.clone(),
            ));
        } else if has_receipt {
            let summary = Self::summary(&state);
            Self::persist(&mut state, summary, store_receipt)?;
        }
        let record = InputRecord {
            request_id: request_id.clone(),
            execution_id: id.clone(),
            status: InputStatus::Queued,
            reason: None,
            received_at: Timestamp::now(),
            processed_at: None,
        };
        Self::view(&mut state, id)?.inputs.push(record.clone());
        state
            .active
            .as_mut()
            .unwrap()
            .mailbox
            .push_back(QueuedInput {
                request_id,
                content,
            });
        Ok(record)
    }

    fn take_inputs(&self, id: &ExecutionId) -> ControlResult<Vec<QueuedInput>> {
        let mut state = self.state.lock().unwrap();
        let view = Self::view(&mut state, id)?;
        if !matches!(
            view.status,
            ExecutionStatus::Running | ExecutionStatus::Waiting
        ) {
            return Err(Self::conflict("execution does not accept input"));
        }
        Ok(state.active.as_mut().unwrap().mailbox.drain(..).collect())
    }

    fn stop(&self, id: &ExecutionId, reason: String) -> ControlResult<bool> {
        let ctx = {
            let mut state = self.state.lock().unwrap();
            let view = Self::view(&mut state, id)?;
            if view.status.is_terminal()
                || matches!(
                    view.status,
                    ExecutionStatus::Finishing | ExecutionStatus::Stopping
                )
            {
                return Ok(false);
            }
            let disable_ready = state
                .active
                .as_ref()
                .is_some_and(|active| active.callback_continuation);
            let summary = Self::summary(&state);
            Self::persist(&mut state, summary, |entry| {
                for record in entry.callbacks.values_mut().filter(|record| {
                    &record.result.origin_execution_id == id
                        || (disable_ready && record.automatic_resume_attempt.as_ref() == Some(id))
                }) {
                    record.origin_stopped = true;
                }
            })?;
            Self::view(&mut state, id)?.status = ExecutionStatus::Stopping;
            let active = state.active.as_mut().unwrap();
            active.cancel_reason = Some(reason.clone());
            let ctx = active.ctx.clone();
            self.publish(&state);
            ctx
        };
        ctx.request_cancel(reason.into())
            .map_err(|e| Self::conflict(&e.to_string()))?;
        Ok(true)
    }

    fn initial_input(&self, id: &ExecutionId) -> ControlResult<Option<RequestId>> {
        let mut state = self.state.lock().unwrap();
        Self::view(&mut state, id)?;
        Ok(state
            .active
            .as_ref()
            .and_then(|active| active.initial_input.clone()))
    }

    fn report(&self, id: &ExecutionId, report: ExecutionReport) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        let view = Self::view(&mut state, id)?;
        if view.status.is_terminal() {
            return Err(Self::conflict("execution has finished"));
        }
        match report {
            ExecutionReport::ResourceRegistered {
                invocation_id,
                resource_id,
            } => {
                if matches!(
                    view.status,
                    ExecutionStatus::Stopping | ExecutionStatus::Finishing
                ) || !view
                    .invocations
                    .iter()
                    .any(|i| i.invocation_id == invocation_id && !i.status.is_terminal())
                {
                    return Err(Self::conflict("resource invocation is inactive"));
                }
                state.active.as_mut().unwrap().resources.insert(resource_id);
            }
            ExecutionReport::ResourceReleased(resource_id) => {
                if !state
                    .active
                    .as_mut()
                    .unwrap()
                    .resources
                    .remove(&resource_id)
                {
                    return Err(Self::conflict("resource was not registered"));
                }
                self.commit_if_clean(&mut state);
            }
            ExecutionReport::InitialInputAccepted(request_id) => {
                if view.status != ExecutionStatus::Preparing || !view.inputs.is_empty() {
                    return Err(Self::conflict(
                        "initial input must be registered during preparation",
                    ));
                }
                view.inputs.push(InputRecord {
                    request_id: request_id.clone(),
                    execution_id: id.clone(),
                    status: InputStatus::Queued,
                    reason: None,
                    received_at: Timestamp::now(),
                    processed_at: None,
                });
                state.active.as_mut().unwrap().initial_input = Some(request_id);
            }
            ExecutionReport::MemoryLoaded(memories) => {
                state.data.memory_view.user_memories = memories;
                state.user_memories_loaded = true;
            }
            ExecutionReport::HistoryLoaded {
                partition,
                messages,
                offset,
            } => {
                if Self::default_partition(&state, &partition) {
                    state.data.memory_view.summary = messages
                        .iter()
                        .rev()
                        .find(|m| m.role == SessionMessageRole::Summary)
                        .map(|m| m.content.clone());
                    state.data.memory_view.history = messages;
                    state.data.memory_view.history_offset = offset;
                    state.history_loaded = true;
                }
            }
            ExecutionReport::HistoryAdded {
                invocation_id,
                partition,
                messages,
            } => {
                if !view
                    .invocations
                    .iter()
                    .any(|v| v.invocation_id == invocation_id)
                {
                    return Err(Self::conflict("history invocation was not registered"));
                }
                if Self::default_partition(&state, &partition) {
                    if state.history_loaded {
                        if let Some(message) = messages
                            .iter()
                            .rev()
                            .find(|m| m.role == SessionMessageRole::Summary)
                        {
                            state.data.memory_view.summary = Some(message.content.clone());
                        }
                        state.data.memory_view.history.extend(messages.clone());
                    }
                }
                let _ = self.events.send(SessionControlEvent::ConversationAppended(
                    ConversationAppended {
                        execution_id: id.clone(),
                        invocation_id,
                        partition,
                        messages,
                    },
                ));
            }
            ExecutionReport::Output {
                invocation_id,
                output_id,
                source,
                content,
            } => {
                if !view
                    .invocations
                    .iter()
                    .any(|v| v.invocation_id == invocation_id)
                {
                    return Err(Self::conflict("output invocation was not registered"));
                }
                let _ = self.events.send(SessionControlEvent::Output {
                    execution_id: id.clone(),
                    invocation_id,
                    output_id,
                    source,
                    content,
                });
            }
            ExecutionReport::DefinitionLoaded(definition) => {
                if matches!(
                    view.status,
                    ExecutionStatus::Stopping | ExecutionStatus::Finishing
                ) {
                    return Err(Self::conflict(
                        "execution is no longer preparing definitions",
                    ));
                }
                if let Some(current) = view
                    .effective
                    .definitions
                    .iter()
                    .find(|d| d.target == definition.target)
                {
                    if current != &definition {
                        return Err(Self::conflict("execution definition cannot change"));
                    }
                } else {
                    view.effective.definitions.push(definition);
                }
            }
            ExecutionReport::InvocationRegistered(invocation) => {
                if matches!(
                    view.status,
                    ExecutionStatus::Finishing | ExecutionStatus::Stopping
                ) || invocation
                    .parent_invocation_id
                    .as_ref()
                    .is_none_or(|parent| {
                        !view.invocations.iter().any(|v| &v.invocation_id == parent)
                    })
                    || view
                        .invocations
                        .iter()
                        .any(|v| v.invocation_id == invocation.invocation_id)
                {
                    return Err(Self::conflict("invalid or duplicate child invocation"));
                }
                view.invocations.push(invocation.clone());
                state
                    .active
                    .as_mut()
                    .unwrap()
                    .pending_cleanup
                    .insert(invocation.invocation_id.clone());
                let _ = self.events.send(SessionControlEvent::InvocationChanged {
                    execution_id: id.clone(),
                    invocation,
                });
            }
            ExecutionReport::InvocationChanged(invocation) => {
                let current = view
                    .invocations
                    .iter_mut()
                    .find(|v| v.invocation_id == invocation.invocation_id)
                    .ok_or_else(|| Self::conflict("invocation was not registered"))?;
                if current.status.is_terminal()
                    || current.parent_invocation_id != invocation.parent_invocation_id
                    || current.kind != invocation.kind
                    || (current.status != InvocationStatus::Preparing
                        && current.plan_id != invocation.plan_id)
                {
                    return Err(Self::conflict(
                        "invocation identity or terminal state cannot change",
                    ));
                }
                *current = invocation.clone();
                let _ = self.events.send(SessionControlEvent::InvocationChanged {
                    execution_id: id.clone(),
                    invocation,
                });
            }
            ExecutionReport::InputProcessed {
                request_id,
                applied,
                reason,
            } => {
                let record = view
                    .inputs
                    .iter_mut()
                    .find(|r| r.request_id == request_id)
                    .ok_or_else(|| Self::conflict("input was not accepted"))?;
                if record.status != InputStatus::Queued {
                    return Err(Self::conflict("input already has a processing decision"));
                }
                record.status = if applied {
                    InputStatus::Applied
                } else {
                    InputStatus::NotApplied
                };
                record.reason = reason;
                record.processed_at = Some(Timestamp::now());
                let _ = self
                    .events
                    .send(SessionControlEvent::InputProcessed(record.clone()));
            }
        }
        state.revision += 1;
        Ok(())
    }

    fn finishing(&self, id: &ExecutionId, outcome: ExecutionOutcome) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        let view = Self::view(&mut state, id)?;
        if view.status.is_terminal() || view.status == ExecutionStatus::Finishing {
            return Err(Self::conflict(
                "execution already has a completion candidate",
            ));
        }
        view.status = ExecutionStatus::Finishing;
        state.active.as_mut().unwrap().candidate = Some(outcome);
        self.publish(&state);
        self.commit_if_clean(&mut state);
        Ok(())
    }

    fn cleaned(&self, id: &ExecutionId, invocation_id: &InvocationId) -> ControlResult<()> {
        let mut state = self.state.lock().unwrap();
        Self::view(&mut state, id)?;
        let active = state
            .active
            .as_mut()
            .ok_or_else(|| Self::conflict("execution is inactive"))?;
        if !active.pending_cleanup.remove(invocation_id) {
            return Err(Self::conflict(
                "invocation cleanup was already reported or not registered",
            ));
        }
        self.commit_if_clean(&mut state);
        Ok(())
    }

    fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<SessionControlEvent> {
        self.events.subscribe()
    }

    fn register_callback(
        &self,
        record: SessionCallbackRecord,
    ) -> ControlResult<SessionCallbackRecord> {
        self.register_session_callback(record)
    }

    fn callback(&self, id: &RequestId, caller: &str) -> Option<SessionCallbackRecord> {
        self.state
            .lock()
            .unwrap()
            .persisted
            .as_ref()?
            .entry
            .callbacks
            .get(id)
            .filter(|record| record.caller_agent_id == caller)
            .cloned()
    }

    fn reject_callback(&self, id: &RequestId) -> ControlResult<()> {
        self.remove_callback(id)
    }

    fn confirm_callback(&self, id: &RequestId, execution: &ExecutionId) -> ControlResult<()> {
        self.update_callback(id, |record| {
            if record.result.execution_id.is_some() {
                return false;
            }
            record.result.execution_id = Some(execution.clone());
            true
        })
    }

    fn claim_callbacks(
        &self,
        execution: &ExecutionId,
        invocation: &InvocationId,
        caller: &str,
        limit: usize,
        close_if_empty: bool,
    ) -> ControlResult<Vec<SessionCallback>> {
        self.claim_session_callbacks(execution, invocation, caller, limit, close_if_empty)
    }
}
