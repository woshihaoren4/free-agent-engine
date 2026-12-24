use super::{
    connection::{MetricsCapability, Outbound},
    planning::SessionPlanningHost,
    registry::{Key, Registry},
    replay::Replay,
};
use crate::{
    protocol::ProtocolError,
    session_host::{DefinitionTarget, LarkPrincipal, SessionFacts, StoredOutcome},
};
use fae_agent::{
    AgentMode, ContextData, ExecutionId, ExecutionOutcome, ExecutionSettings, ExecutionStatus,
    MemoryView, PlanDocument, PlanTarget, PlanningContext, RequestId, SessionConfig,
    SessionControlError, SessionControlEvent, SessionHandle, SessionId, SessionLifecycle,
    SessionOperation, SessionReservation, SingleAgentEnv, SingleAgentPlanBuilder, UserId, UserInfo,
    WorkflowEnv, WorkspaceBinding, create_plan_document, find_plan_document, plan_filename_suffix,
    protocol::*,
};
use fae_engine::{
    EngineAdapters, SessionCoordinator, SessionRuntime, StoredSessionConfig, TodoTool,
    name_from_query,
};
use std::{
    collections::{BTreeSet, HashMap},
    io::ErrorKind,
    path::Path,
    sync::Arc,
};
use tokio::sync::{mpsc, oneshot};

mod metrics;

pub enum Command {
    Create {
        request: Message,
        out: Outbound,
        reply: oneshot::Sender<ResponseMessage>,
    },
    Request {
        request: Message,
        out: Outbound,
    },
    Detach {
        lease: String,
    },
    Control(SessionControlEvent),
    CreatePlanDocument {
        execution_id: ExecutionId,
        path: String,
        reply: oneshot::Sender<anyhow::Result<PlanDocument>>,
    },
    InternalStart {
        input: String,
        occurrence: fae_agent::TimerOccurrence,
        reply: oneshot::Sender<Result<String, ProtocolError>>,
    },
    Stop(Option<oneshot::Sender<anyhow::Result<()>>>),
}

pub struct Actor {
    registry: Arc<Registry>,
    commands: mpsc::WeakSender<Command>,
    key: Key,
    stream: String,
    target: DefinitionTarget,
    info: SessionFacts,
    initial_config: Option<SessionConfig>,
    name_pending: bool,
    history_targets: BTreeSet<String>,
    handle: Option<SessionHandle>,
    builder: SingleAgentPlanBuilder,
    lark_hook: Option<crate::lark::hook::LarkHook>,
    engine: Option<EngineAdapters>,
    coordinator: Option<Arc<SessionCoordinator>>,
    snapshot: Option<Arc<fae_agent::plugin::PluginSnapshot>>,
    subscribers: HashMap<String, Outbound>,
    external_request_id: Option<String>,
    stop: bool,
    stop_reply: Option<oneshot::Sender<anyhow::Result<()>>>,
    replay: Replay,
    thinking_replay: Option<Replay>,
    timer_occurrence: Option<fae_agent::TimerOccurrence>,
    round_reserved: bool,
    done: tokio::sync::watch::Sender<Option<String>>,
}

impl Actor {
    pub fn new(
        registry: Arc<Registry>,
        key: Key,
        stream: String,
        target: DefinitionTarget,
        info: SessionFacts,
        builder: SingleAgentPlanBuilder,
        tx: mpsc::Sender<Command>,
        done: tokio::sync::watch::Sender<Option<String>>,
    ) -> Self {
        let now = fae_agent::Timestamp::now();
        let config = SessionConfig {
            session_id: SessionId::new(info.session_id.clone()).expect("validated session"),
            name: info.name.clone(),
            lifecycle: SessionLifecycle::Open,
            created_at: now.clone(),
            updated_at: now,
            target: match &target {
                DefinitionTarget::Agent { .. } => PlanTarget::Agent {
                    agent_id: key.target.clone(),
                },
                DefinitionTarget::Workflow { workflow_id, .. } => PlanTarget::Workflow {
                    workflow_id: workflow_id.clone(),
                },
                DefinitionTarget::PluginPlan { plan_id, config } => PlanTarget::PluginPlan {
                    plan_id: plan_id.clone(),
                    config: config.clone(),
                },
            },
            workspace: WorkspaceBinding {
                root: info.workspace.to_string_lossy().into(),
                project_files: vec![],
            },
            options: Default::default(),
            channels: vec![],
            plan_file_dir: None,
        };
        let name_pending = config.name.is_empty();
        let thinking_replay = matches!(target, DefinitionTarget::Agent { .. }).then(Replay::new);
        Self {
            registry,
            commands: tx.downgrade(),
            history_targets: BTreeSet::from([key.target.clone()]),
            key,
            stream,
            target,
            info,
            initial_config: Some(config),
            name_pending,
            handle: None,
            builder,
            lark_hook: None,
            engine: None,
            coordinator: None,
            snapshot: None,
            subscribers: HashMap::new(),
            external_request_id: None,
            stop: false,
            stop_reply: None,
            replay: Replay::new(),
            thinking_replay,
            timer_occurrence: None,
            round_reserved: false,
            done,
        }
    }
    pub fn configure(&mut self, create: &SessionCreateRequest, saved: Option<StoredSessionConfig>) {
        let config = self.initial_config.as_mut().expect("not running");
        self.name_pending = create.name.trim().is_empty();
        config.name = if self.name_pending {
            String::new()
        } else {
            create.name.clone()
        };
        config.target = create.target.clone();
        config.options = create.options.clone();
        config.channels = create.channels.clone();
        match saved {
            Some(StoredSessionConfig::Snapshot(entry)) => {
                self.name_pending = entry.name_pending.unwrap_or(false);
                let saved = entry.summary.session_config;
                self.history_targets.extend(entry.history_targets);
                self.history_targets
                    .insert(saved.target.definition_id().into());
                config.name = saved.name;
                if saved.target == config.target {
                    if saved.workspace.root == config.workspace.root {
                        config.plan_file_dir = saved.plan_file_dir;
                    }
                    config.options = saved.options;
                    config.lifecycle = saved.lifecycle;
                    config.created_at = saved.created_at;
                }
            }
            Some(StoredSessionConfig::Workspace(_)) | None => {}
        }
    }
    pub fn reserve_internal_round(&mut self) {
        self.round_reserved = true;
    }
    pub fn bind_lark_environment(&mut self, binding: LarkPrincipal) {
        let hook = crate::lark::hook::LarkHook::new(
            self.info.target_id.clone(),
            self.info.session_id.clone(),
            binding,
        );
        self.builder.add_hook(hook.clone());
        self.lark_hook = Some(hook);
    }
    fn handle(&self) -> &SessionHandle {
        self.handle.as_ref().expect("actor initialized")
    }
    fn summary(&self) -> SessionSummary {
        self.handle().read_summary()
    }
    fn record_session_use(&self) {
        if let Err(error) = self.save_session(self.summary(), self.name_pending) {
            eprintln!("save session catalog for {}: {error:#}", self.key.session);
        }
    }
    fn save_session(
        &self,
        summary: SessionSummary,
        name_pending: bool,
    ) -> Result<(), ProtocolError> {
        SessionRuntime::with_host_dir(&self.registry.home)
            .save_session(
                &self.key.target,
                &self.key.user,
                summary,
                name_pending,
                self.history_targets.iter().cloned().collect(),
            )
            .map_err(|error| ProtocolError::new("storage_failed", error))
    }
    fn active(&self) -> Option<ExecutionId> {
        self.summary().active_execution
    }
    async fn clean(&self) -> anyhow::Result<()> {
        let runtime = SessionRuntime::with_host_dir(&self.registry.home);
        let config = self.summary().session_config;
        let target = config.target.definition_id();
        let mut targets = self.history_targets.clone();
        targets.insert(target.into());
        // Older snapshots did not record execution target overrides. Generated
        // IDs are unique; the shared literal `default` requires explicit ownership.
        if self.key.session != "default" {
            match tokio::fs::read_dir(self.registry.home.join("session")).await {
                Ok(mut entries) => {
                    while let Some(entry) = entries.next_entry().await? {
                        if entry.file_type().await?.is_dir()
                            && let Ok(target) = entry.file_name().into_string()
                            && runtime
                                .session_path(&target, &self.key.user, &self.key.session)?
                                .try_exists()?
                        {
                            targets.insert(target);
                        }
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let todos = TodoTool::with_host_dir(&self.registry.home);
        for target in targets {
            if self.key.session == "default"
                && target != self.key.target
                && tokio::fs::try_exists(runtime.session_config_path(
                    &target,
                    &self.key.user,
                    &self.key.session,
                )?)
                .await?
            {
                // A different Agent can also own a persisted `default` session.
                continue;
            }
            todos
                .delete_session_state(&target, &self.key.user, &self.key.session)
                .await?;
            runtime
                .delete(&target, &self.key.user, &self.key.session)
                .await?;
        }
        if self.lark_hook.is_some() {
            super::acceptance::forget_session(&self.registry.home, &self.key)?;
            remove_session_file(&self.registry.lark_binding_path(&self.key)).await?;
        }
        remove_session_file(&runtime.session_config_path(
            &self.key.target,
            &self.key.user,
            &self.key.session,
        )?)
        .await
    }
    async fn create_plan_document(
        &self,
        execution_id: &ExecutionId,
        path: &str,
    ) -> anyhow::Result<PlanDocument> {
        let mut summary = self.summary();
        anyhow::ensure!(
            summary.active_execution.as_ref() == Some(execution_id),
            "plan document creation requires the active execution"
        );
        let config = &summary.session_config;
        anyhow::ensure!(
            config
                .plan_file_dir
                .as_deref()
                .is_none_or(|dir| dir.trim().is_empty()),
            "this session already has a plan document"
        );
        let PlanTarget::Agent { agent_id } = &config.target else {
            anyhow::bail!("plan document creation requires a Single Agent");
        };
        let doc = create_plan_document(
            std::path::Path::new(&config.workspace.root),
            path,
            agent_id,
            &self.key.user,
            &self.key.session,
        )
        .await?;
        let result = self.coordinator.as_ref().unwrap().save_plan_file_dir(
            execution_id,
            doc.directory.to_string_lossy().into_owned(),
            |config| {
                summary.session_config = config.clone();
                self.save_session(summary, self.name_pending)
                    .map_err(anyhow::Error::msg)
            },
        );
        if let Err(error) = result {
            let _ = tokio::fs::remove_file(&doc.file).await;
            return Err(error);
        }
        Ok(doc)
    }
    fn storage_key(&self) -> Key {
        let config = self.summary().session_config;
        let (kind, target) = match config.target {
            PlanTarget::Agent { agent_id } => ("agent", agent_id),
            PlanTarget::Workflow { workflow_id } => ("workflow", workflow_id),
            PlanTarget::PluginPlan { plan_id, .. } => ("plugin_plan", plan_id),
        };
        Key {
            kind: kind.into(),
            target,
            user: self.key.user.clone(),
            session: self.key.session.clone(),
        }
    }
    fn event(&mut self, payload: EventPayload, request_id: Option<RequestId>) {
        // Thinking does not consume legacy sequence numbers or replay capacity.
        let reasoning =
            matches!(&payload, EventPayload::OutputDelta(delta) if delta.reasoning().is_some());
        if self.thinking_replay.is_some() {
            self.publish(&payload, request_id.clone(), true);
        }
        if !reasoning {
            self.publish(&payload, request_id, false);
        }
    }

    fn stream_id(&self, thinking: bool) -> String {
        if thinking {
            format!("{}-thinking", self.stream)
        } else {
            self.stream.clone()
        }
    }

    fn publish(&mut self, payload: &EventPayload, request_id: Option<RequestId>, thinking: bool) {
        let streaming = matches!(
            payload,
            EventPayload::OutputDelta(_) | EventPayload::InvocationChanged(_)
        );
        let session_id = self.handle().key().session_id;
        let stream_id = self.stream_id(thinking);
        let replay = if thinking {
            self.thinking_replay.as_mut().expect("Agent stream")
        } else {
            &mut self.replay
        };
        let seq = replay.next_seq();
        if streaming && self.subscribers.is_empty() {
            replay.discard();
            return;
        }
        let event =
            Message::event(session_id, stream_id, seq, request_id, payload.clone()).unwrap();
        let failed: Vec<_> = self
            .subscribers
            .iter()
            .filter(|(_, out)| (out.thinking && self.thinking_replay.is_some()) == thinking)
            .filter(|(_, out)| !out.send(ServerFrame::Event(event.clone())))
            .map(|(id, _)| id.clone())
            .collect();
        for id in failed {
            if let Some(out) = self.subscribers.remove(&id) {
                if !self.subscribers.values().any(|o| o.id == out.id) {
                    self.registry.detach(&self.key, &self.stream, &out.id);
                }
            }
        }
        let replay = if thinking {
            self.thinking_replay.as_mut().expect("Agent stream")
        } else {
            &mut self.replay
        };
        if streaming && self.subscribers.is_empty() {
            replay.discard();
        } else {
            replay.push(event);
        }
    }
    async fn cancel(&mut self, reason: &str) -> Result<(), ProtocolError> {
        let id = self
            .active()
            .ok_or_else(|| ProtocolError::new("round_not_active", "Execution is not active"))?;
        self.handle()
            .stop(&id, reason.into())
            .map_err(control_error)?;
        Ok(())
    }
    async fn start(
        &mut self,
        settings: ExecutionSettings,
        content: Content,
        request_id: Option<RequestId>,
    ) -> Result<String, ProtocolError> {
        let config = self.summary().session_config;
        let own_workspace =
            settings.target == config.target && settings.workspace == config.workspace.root;
        let interactive_agent = self.timer_occurrence.is_none()
            && matches!(&config.target, PlanTarget::Agent { .. })
            && own_workspace;
        let explicit_plan = settings.options.mode == Some(AgentMode::Plan);
        if explicit_plan && !interactive_agent {
            return Err(ProtocolError::new(
                "invalid_message",
                "Plan mode requires an interactive Single Agent using the session workspace",
            ));
        }
        // Validate input before creating the Preparing execution.
        let input = match &settings.target {
            PlanTarget::Agent { .. } => Some(input_data(&content).await?),
            PlanTarget::Workflow { .. } => {
                if settings.options.mode.is_some() {
                    return Err(ProtocolError::new(
                        "invalid_message",
                        "Workflow does not accept Agent mode",
                    ));
                }
                workflow_input(&content)?;
                None
            }
            PlanTarget::PluginPlan { .. } => {
                if settings.options.mode.is_some() {
                    return Err(ProtocolError::new(
                        "invalid_message",
                        "Plugin Plan does not accept Agent mode",
                    ));
                }
                None
            }
        };
        let document = if interactive_agent && settings.options.mode != Some(AgentMode::Todo) {
            if let Some(directory) = config
                .plan_file_dir
                .as_deref()
                .filter(|dir| !dir.trim().is_empty())
            {
                Some(
                    find_plan_document(
                        directory.into(),
                        config.target.definition_id(),
                        &self.key.user,
                        &self.key.session,
                    )
                    .await
                    .map_err(|error| ProtocolError::new("storage_failed", error))?,
                )
            } else {
                None
            }
        } else {
            None
        };
        let snapshot = self.registry.plugins.snapshot();
        if self
            .snapshot
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &snapshot))
        {
            let mut builder = self.builder.clone();
            builder.set_workspace(self.info.workspace.clone());
            builder.add_hook(super::workspace::WorkspaceHookBuilder::new(
                self.info.workspace.clone(),
            ));
            let adapters = super::engine::build_engine_with_snapshot(
                fae_agent::FAEWorkflowMetadataLoader::with_home_dir(&self.registry.home),
                builder,
                self.registry.timer.clone(),
                self.registry.plugins.clone(),
                snapshot.clone(),
            )
            .await
            .map_err(|e| ProtocolError::new("internal_error", e))?;
            self.coordinator
                .as_ref()
                .unwrap()
                .replace_engine(adapters.engine.clone())
                .map_err(control_error)?;
            self.engine = Some(adapters);
            self.snapshot = Some(snapshot);
        }
        self.validate_target(&settings.target).await?;
        if self.round_reserved {
            self.round_reserved = false;
        } else {
            let mut binding = self.key.clone();
            binding.target = match &settings.target {
                PlanTarget::Agent { agent_id } => agent_id.clone(),
                PlanTarget::Workflow { workflow_id } => workflow_id.clone(),
                PlanTarget::PluginPlan { plan_id, .. } => plan_id.clone(),
            };
            self.registry.reserve_round(&binding)?;
        }
        let timer = match &settings.target {
            PlanTarget::Agent { agent_id } => Some(Arc::new(fae_agent::TimerExecutionBinding {
                owner: fae_agent::TimerOwner {
                    agent_id: agent_id.clone(),
                    user_id: self.key.user.clone(),
                },
                source: match &self.target {
                    DefinitionTarget::Agent { source } if agent_id == &self.key.target => {
                        source.clone()
                    }
                    _ => fae_agent::SingleAgentSource::AgentId(agent_id.clone()),
                },
                workspace: settings.workspace.clone().into(),
            })),
            _ => None,
        };
        let environment = fae_agent::ExecutionEnvironment {
            origin: self.timer_occurrence.as_ref().map(|_| "timer".into()),
            timer,
        };
        let execution = match self
            .handle()
            .prepare_with_environment(settings.clone(), environment)
        {
            Ok(execution) => execution,
            Err(error) => {
                self.registry.finish_round(&self.key);
                return Err(control_error(error));
            }
        };
        if let Some(request_id) = request_id {
            execution
                .session
                .report(
                    &execution.execution_id,
                    fae_agent::ExecutionReport::InitialInputAccepted(request_id),
                )
                .map_err(control_error)?;
        }
        if self.name_pending
            && let Some(name) = input
                .as_ref()
                .and_then(|input| name_from_query(&input.text))
            && self
                .coordinator
                .as_ref()
                .unwrap()
                .name_from_initial_query(&execution.execution_id, name)
        {
            self.name_pending = false;
        }
        self.history_targets
            .insert(settings.target.definition_id().into());
        self.record_session_use();
        let id = execution.execution_id.to_string();
        let engine = self.engine.as_ref().unwrap().engine.clone();
        let user = self.key.user.clone();
        let session_id = self.key.session.clone();
        let original_target = self.target.clone();
        let original_id = self.key.target.clone();
        let planning = (explicit_plan || document.is_some()).then(|| PlanningContext {
            document,
            filename_suffix: plan_filename_suffix(
                config.target.definition_id(),
                &user,
                &session_id,
            ),
            host: Arc::new(SessionPlanningHost {
                actor: self.commands.clone(),
                execution_id: execution.execution_id.clone(),
            }),
        });
        tokio::spawn(async move {
            match settings.target {
                PlanTarget::Agent { agent_id } => {
                    let source = match original_target {
                        DefinitionTarget::Agent { source } if agent_id == original_id => source,
                        _ => fae_agent::SingleAgentSource::AgentId(agent_id),
                    };
                    let input = input.unwrap();
                    let (env, _) = SingleAgentEnv::new_with_user_id(source, input.text, user);
                    let mut env = env
                        .with_images(input.images.unwrap_or_default())
                        .with_session_id(session_id);
                    env.mode = settings.options.mode.map(|mode| mode.as_str().into());
                    if let Some(planning) = planning {
                        env = env.with_planning_context(planning);
                    }
                    if let Err(error) = fae_engine::execute_session(&engine, execution, env).await {
                        eprintln!("session execution: {error:#}");
                    }
                }
                PlanTarget::Workflow { workflow_id } => {
                    let (env, _) = WorkflowEnv::new_with_user_id(
                        workflow_id,
                        workflow_input(&content).unwrap(),
                        user,
                    );
                    if let Err(error) = fae_engine::execute_session(&engine, execution, env).await {
                        eprintln!("workflow execution: {error:#}");
                    }
                }
                PlanTarget::PluginPlan { plan_id, config } => {
                    if let Err(error) =
                        fae_engine::execute_session_plan(&engine, execution, plan_id, config).await
                    {
                        eprintln!("plugin Plan execution: {error:#}");
                    }
                }
            }
        });
        Ok(id)
    }
    async fn input_receipt(
        &mut self,
        request: &Message,
        content: &Content,
        steer: bool,
    ) -> Result<Option<ResponsePayload>, ProtocolError> {
        // Durable gateway receipts use the public request_id, never an extra payload field.
        if self.lark_hook.is_none() {
            return Ok(None);
        }
        let id = request.request_id.as_ref().unwrap().as_str();
        let digest = crate::lark::identity::hash(&[&serde_json::to_string(request).unwrap()]);
        let _lock = super::acceptance::lock(&self.registry.home, id).await?;
        if let Some(receipt) =
            super::acceptance::read(&self.registry.home, id, &self.key, Some(&digest))?
        {
            if receipt.uncertain {
                return Err(ProtocolError::new(
                    "acceptance_unknown",
                    "Acceptance is unknown; do not retry",
                ));
            }
            let execution_id =
                ExecutionId::new(receipt.round_id.ok_or_else(|| {
                    ProtocolError::new("acceptance_unknown", "Missing execution")
                })?)
                .unwrap();
            return Ok(Some(if receipt.supplemented {
                ResponsePayload::SessionExecutionSteer(InputAccepted {
                    execution_id,
                    request_id: request.request_id.clone().unwrap(),
                    accepted: true,
                })
            } else {
                ResponsePayload::SessionExecutionStart(ExecutionAccepted {
                    execution_id,
                    accepted: true,
                })
            }));
        }
        let environment = self
            .lark_hook
            .as_ref()
            .unwrap()
            .load_message(&self.registry.home, id)
            .await
            .map_err(|e| ProtocolError::new("lark_environment", e))?;
        // Validate resource references before storing uncertain admission.
        let _ = input_data(content).await?;
        super::acceptance::write(
            &self.registry.home,
            id,
            &self.key,
            digest,
            None,
            true,
            steer,
        )?;
        self.lark_hook
            .as_ref()
            .unwrap()
            .replace_environment(environment);
        Ok(None)
    }
    async fn request(
        &mut self,
        request: &Message,
        out: &Outbound,
    ) -> Result<ResponsePayload, ProtocolError> {
        let body = request
            .as_request()
            .map_err(|e| ProtocolError::new("invalid_message", e))?;
        match body {
            RequestPayload::SessionCreate(_) => Ok(ResponsePayload::SessionCreate(self.summary())),
            RequestPayload::SessionGet(_) => Ok(ResponsePayload::SessionGet(self.summary())),
            RequestPayload::SessionSubscribe(cursor) => {
                let thinking = out.thinking && self.thinking_replay.is_some();
                let stream_id = self.stream_id(thinking);
                if cursor.stream_id.as_ref().is_some_and(|s| s != &stream_id) {
                    return Err(ProtocolError::new(
                        "resume_expired",
                        "Stream no longer exists; execution was not rerun",
                    ));
                }
                let feed = if thinking {
                    self.thinking_replay.as_ref().expect("Agent stream")
                } else {
                    &self.replay
                };
                let snapshot_seq = feed.seq;
                let replay = cursor.after_seq.map(|seq| feed.after(seq)).transpose()?;
                let subscription_id = self
                    .subscribers
                    .iter()
                    .find(|(_, o)| o.id == out.id)
                    .map(|(id, _)| id.clone())
                    .unwrap_or_else(wd_tools::uuid::v4);
                self.subscribers
                    .insert(subscription_id.clone(), out.clone());
                self.registry.subscribed(&self.key, &out.id);
                if cursor.stream_id.is_none() {
                    self.record_session_use();
                }
                // Response is queued before replay and live events.
                let data = ResponsePayload::SessionSubscribe(SubscribeResult {
                    subscription_id,
                    stream_id,
                    snapshot_seq,
                    snapshot: self.summary(),
                    replay: ReplayCapabilities {
                        max_events: 4096,
                        max_bytes: 16 * 1024 * 1024,
                        persistent: false,
                    },
                });
                let response = ResponseMessage::success(
                    request,
                    request.session_id.clone(),
                    "Subscribed",
                    Some(data.clone()),
                )
                .unwrap();
                out.send(ServerFrame::Response(response));
                if let Some(events) = replay {
                    for event in events {
                        out.send(ServerFrame::Event(event));
                    }
                }
                Ok(data)
            }
            RequestPayload::SessionUnsubscribe(args) => {
                if self
                    .subscribers
                    .get(&args.subscription_id)
                    .is_some_and(|o| o.id != out.id)
                {
                    return Err(ProtocolError::new(
                        "forbidden",
                        "Subscription belongs to another connection",
                    ));
                }
                let unsubscribed = self.subscribers.remove(&args.subscription_id).is_some();
                if !self.subscribers.values().any(|o| o.id == out.id) {
                    self.registry.detach(&self.key, &self.stream, &out.id);
                }
                Ok(ResponsePayload::SessionUnsubscribe(UnsubscribeResult {
                    subscription_id: args.subscription_id.clone(),
                    unsubscribed,
                }))
            }
            RequestPayload::SessionExecutionStart(args) => {
                let config = self.summary().session_config;
                let target = args.target.clone().unwrap_or(config.target);
                if self.lark_hook.is_some() && target != self.summary().session_config.target {
                    return Err(ProtocolError::new(
                        "session_binding_conflict",
                        "Lark session target is immutable",
                    ));
                }
                let key = self.storage_key();
                let workspace = super::workspace::SessionWorkspace::new(&self.registry.home, &key)?
                    .resolve(
                        args.workspace.as_deref().map(std::path::Path::new),
                        Some(std::path::Path::new(&config.workspace.root)),
                    )?;
                let settings = ExecutionSettings {
                    target,
                    workspace: workspace.to_string_lossy().into(),
                    options: args.options.clone().unwrap_or(config.options),
                    definitions: vec![],
                };
                if let Some(response) = self.input_receipt(request, &args.input, false).await? {
                    return Ok(response);
                }
                let id = self
                    .start(settings, args.input.clone(), request.request_id.clone())
                    .await?;
                let execution_id = ExecutionId::new(id.clone()).unwrap();
                if self.lark_hook.is_some() {
                    let rid = request.request_id.as_ref().unwrap().as_str();
                    let digest =
                        crate::lark::identity::hash(&[&serde_json::to_string(request).unwrap()]);
                    super::acceptance::write(
                        &self.registry.home,
                        rid,
                        &self.key,
                        digest,
                        Some(id),
                        false,
                        false,
                    )?;
                    self.external_request_id = Some(rid.into());
                }
                Ok(ResponsePayload::SessionExecutionStart(ExecutionAccepted {
                    execution_id,
                    accepted: true,
                }))
            }
            RequestPayload::SessionExecutionSteer(args) => {
                input_data(&args.input).await?;
                if let Some(response) = self.input_receipt(request, &args.input, true).await? {
                    return Ok(response);
                }
                self.handle()
                    .steer(
                        &args.execution_id,
                        request.request_id.clone().unwrap(),
                        args.input.clone(),
                    )
                    .map_err(control_error)?;
                if self.lark_hook.is_some() {
                    let rid = request.request_id.as_ref().unwrap().as_str();
                    let digest =
                        crate::lark::identity::hash(&[&serde_json::to_string(request).unwrap()]);
                    super::acceptance::write(
                        &self.registry.home,
                        rid,
                        &self.key,
                        digest,
                        Some(args.execution_id.to_string()),
                        false,
                        true,
                    )?;
                }
                Ok(ResponsePayload::SessionExecutionSteer(InputAccepted {
                    execution_id: args.execution_id.clone(),
                    request_id: request.request_id.clone().unwrap(),
                    accepted: true,
                }))
            }
            RequestPayload::SessionExecutionStop(args) => {
                let accepted = self
                    .handle()
                    .stop(
                        &args.execution_id,
                        args.reason
                            .clone()
                            .unwrap_or_else(|| "Cancelled by client".into()),
                    )
                    .map_err(control_error)?;
                let status = self
                    .handle()
                    .execution(Some(&args.execution_id))
                    .map_err(control_error)?
                    .status;
                Ok(ResponsePayload::SessionExecutionStop(ExecutionStopResult {
                    execution_id: args.execution_id.clone(),
                    accepted,
                    status,
                }))
            }
            RequestPayload::SessionExecutionGet(args) => {
                let mut execution = match self.handle().execution(args.execution_id.as_ref()) {
                    Ok(view) => Some(view),
                    Err(error) if args.execution_id.is_some() => return Err(control_error(error)),
                    Err(_) => None,
                };
                let acceptance = if let Some(rid) = &args.input_request_id {
                    let latest = self.handle().execution(None).ok();
                    let input = latest
                        .as_ref()
                        .and_then(|e| e.inputs.iter().find(|i| &i.request_id == rid))
                        .cloned();
                    let receipt = if self.lark_hook.is_some() {
                        super::acceptance::read(&self.registry.home, rid.as_str(), &self.key, None)?
                    } else {
                        None
                    };
                    let execution_id =
                        input.as_ref().map(|i| i.execution_id.clone()).or_else(|| {
                            receipt
                                .as_ref()
                                .and_then(|r| r.round_id.as_ref())
                                .and_then(|id| ExecutionId::new(id.clone()).ok())
                        });
                    let certainty =
                        if input.is_some() || receipt.as_ref().is_some_and(|r| !r.uncertain) {
                            AcceptanceCertainty::Known
                        } else {
                            AcceptanceCertainty::Unknown
                        };
                    if let Some(id) = &execution_id {
                        execution = execution.filter(|e| &e.execution_id == id);
                    }
                    let outcome = receipt
                        .as_ref()
                        .and_then(|r| r.outcome.as_ref())
                        .map(StoredOutcome::public)
                        .or_else(|| execution.as_ref().and_then(|e| e.outcome.clone()));
                    Some(AcceptanceFact {
                        request_id: rid.clone(),
                        certainty,
                        execution_id,
                        input,
                        outcome,
                    })
                } else {
                    None
                };
                Ok(ResponsePayload::SessionExecutionGet(ExecutionGetResult {
                    execution,
                    acceptance,
                    metrics: None,
                }))
            }
            RequestPayload::SessionConversationList(args) => {
                if args.limit > 100 {
                    return Err(ProtocolError::new(
                        "invalid_message",
                        "History page limit is 100",
                    ));
                }
                let key = self.storage_key();
                let response = SessionRuntime::with_host_dir(&self.registry.home)
                    .query_page(
                        &key.target,
                        &key.user,
                        &key.session,
                        Some(args.limit),
                        Some(args.offset),
                    )
                    .await
                    .map_err(|e| ProtocolError::new("internal_error", e))?;
                let fae_agent::SessionResponse::History { messages, .. } = response else {
                    unreachable!()
                };
                let next_offset = (messages.len() == args.limit && args.limit > 0)
                    .then_some(args.offset + messages.len());
                Ok(ResponsePayload::SessionConversationList(ConversationPage {
                    partition: ConversationPartition {
                        target_id: key.target,
                        user_id: key.user,
                        session_id: self.handle().key().session_id,
                    },
                    offset: args.offset,
                    next_offset,
                    messages,
                }))
            }
            RequestPayload::SessionConversationClear(_) => {
                let reservation =
                    SessionReservation::new(self.handle().clone(), SessionOperation::Clear)
                        .map_err(control_error)?;
                let key = self.storage_key();
                self.registry.begin_clean(&key)?;
                let result = SessionRuntime::with_host_dir(&self.registry.home)
                    .delete(&key.target, &key.user, &key.session)
                    .await;
                self.registry.end_clean(&key);
                result.map_err(|e| ProtocolError::new("internal_error", e))?;
                self.handle()
                    .commit_clear(reservation.token())
                    .map_err(control_error)?;
                Ok(ResponsePayload::SessionConversationClear(
                    ConversationClearResult { cleared: true },
                ))
            }
            RequestPayload::SessionClean(_) => {
                let _reservation =
                    SessionReservation::new(self.handle().clone(), SessionOperation::Clear)
                        .map_err(control_error)?;
                self.clean()
                    .await
                    .map_err(|error| ProtocolError::new("storage_failed", error))?;
                Ok(ResponsePayload::SessionClean(ConversationClearResult {
                    cleared: true,
                }))
            }
            RequestPayload::SessionConfigUpdate(args) => {
                let reservation =
                    SessionReservation::new(self.handle().clone(), SessionOperation::Configure)
                        .map_err(control_error)?;
                let mut update = args.clone();
                let mut proposed = self.summary();
                let config = &mut proposed.session_config;
                if let Some(target) = &update.target {
                    if target != &config.target
                        && (self.lark_hook.is_some()
                            || config.channels.iter().any(|channel| {
                                matches!(channel, fae_agent::ChannelBinding::Lark { .. })
                            }))
                    {
                        return Err(ProtocolError::new(
                            "session_binding_conflict",
                            "Lark session target is immutable",
                        ));
                    }
                    self.validate_target(target).await?;
                    if target != &config.target {
                        config.plan_file_dir = None;
                    }
                    config.target = target.clone();
                }
                if let Some(workspace) = &update.workspace {
                    let store =
                        super::workspace::SessionWorkspace::new(&self.registry.home, &self.key)?;
                    let path = store.resolve(Some(std::path::Path::new(workspace)), None)?;
                    if path != std::path::Path::new(&config.workspace.root) {
                        config.plan_file_dir = None;
                    }
                    config.workspace.root = path.to_string_lossy().into();
                    update.workspace = Some(config.workspace.root.clone());
                }
                if let Some(name) = &update.name {
                    config.name.clone_from(name);
                }
                if let Some(options) = &update.options {
                    config.options.clone_from(options);
                }
                // Persist before committing so storage errors leave the live configuration unchanged.
                let name_pending = self.name_pending && update.name.is_none();
                self.save_session(proposed, name_pending)?;
                let config = self
                    .handle()
                    .commit_config(reservation.token(), update)
                    .map_err(control_error)?;
                self.name_pending = name_pending;
                Ok(ResponsePayload::SessionConfigUpdate(config))
            }
            RequestPayload::SessionArchive(_) => {
                self.handle().archive().map_err(control_error)?;
                Ok(ResponsePayload::SessionArchive(self.summary()))
            }
            _ => Err(ProtocolError::new(
                "unsupported_operation",
                "Expected session operation",
            )),
        }
    }
    async fn validate_target(&self, target: &PlanTarget) -> Result<(), ProtocolError> {
        match target {
            PlanTarget::Agent { agent_id } => {
                self.builder
                    .load_config(&fae_agent::SingleAgentSource::AgentId(agent_id.clone()))
                    .await
                    .map_err(|e| ProtocolError::new("config_not_found", e))?;
            }
            PlanTarget::Workflow { workflow_id } => {
                use fae_agent::WorkflowMetadataLoader;
                fae_agent::FAEWorkflowMetadataLoader::with_home_dir(&self.registry.home)
                    .load(workflow_id)
                    .await
                    .map_err(|e| ProtocolError::new("config_not_found", e))?;
            }
            PlanTarget::PluginPlan { plan_id, .. } => {
                if self
                    .engine
                    .as_ref()
                    .is_none_or(|a| a.bridges.plan(plan_id).is_none())
                {
                    return Err(ProtocolError::new("plan_not_found", plan_id));
                }
            }
        }
        Ok(())
    }
    async fn control_event(&mut self, event: SessionControlEvent) {
        let payload = match event {
            SessionControlEvent::ConfigUpdated(config) => {
                EventPayload::ConfigUpdated(ConfigUpdated { config })
            }
            SessionControlEvent::ConversationAppended(data) => {
                EventPayload::ConversationAppended(data)
            }
            SessionControlEvent::Output {
                execution_id,
                invocation_id,
                output_id,
                source,
                content,
            } => EventPayload::OutputDelta(OutputDelta {
                execution_id,
                invocation_id,
                output_id,
                source,
                content,
            }),
            SessionControlEvent::InvocationChanged {
                execution_id,
                invocation,
            } => EventPayload::InvocationChanged(InvocationChanged {
                execution_id,
                invocation,
            }),
            SessionControlEvent::InputProcessed(input) => match input.status {
                fae_agent::InputStatus::Applied => EventPayload::InputApplied(InputApplied {
                    execution_id: input.execution_id,
                    request_id: input.request_id,
                    applied_at: input.processed_at.unwrap_or_else(fae_agent::Timestamp::now),
                }),
                _ => EventPayload::InputNotApplied(InputNotApplied {
                    execution_id: input.execution_id,
                    request_id: input.request_id,
                    reason: input
                        .reason
                        .unwrap_or_else(|| "Input was not applied".into()),
                    processed_at: input.processed_at.unwrap_or_else(fae_agent::Timestamp::now),
                }),
            },
            SessionControlEvent::StateChanged(view) => {
                if view.status == ExecutionStatus::Running {
                    if let (Some(timer), Some(o)) = (&self.registry.timer, &self.timer_occurrence) {
                        if let Err(e) = timer
                            .acknowledge(
                                &o.owner,
                                &o.occurrence_id,
                                fae_agent::TimerOccurrenceStatus::Running,
                                Some(view.execution_id.to_string()),
                                None,
                            )
                            .await
                        {
                            eprintln!("timer running receipt: {e:#}");
                            let _ = self.cancel("Timer receipt failed").await;
                        }
                    }
                }
                EventPayload::ExecutionStateChanged(ExecutionStateChanged {
                    execution_id: view.execution_id,
                    status: view.status,
                    reason: None,
                })
            }
            SessionControlEvent::Finished {
                execution_id,
                outcome,
            } => {
                let stored = match &outcome {
                    ExecutionOutcome::Succeeded { result } => StoredOutcome::Succeeded {
                        result: match result.as_slice() {
                            [ContentBlock::Json { value }] => value.clone(),
                            _ => serde_json::to_value(result).unwrap(),
                        },
                    },
                    ExecutionOutcome::Failed { error } => StoredOutcome::Failed {
                        message: error.message.clone(),
                    },
                    ExecutionOutcome::Cancelled { reason } => StoredOutcome::Cancelled {
                        reason: reason.clone(),
                    },
                };
                if let Some(o) = self.timer_occurrence.take() {
                    if let Some(timer) = &self.registry.timer {
                        use fae_agent::TimerOccurrenceStatus as Status;
                        let (status, error) = match &stored {
                            StoredOutcome::Succeeded { .. } => (Status::Succeeded, None),
                            StoredOutcome::Failed { message } => {
                                (Status::Failed, Some(message.clone()))
                            }
                            StoredOutcome::Cancelled { reason } => {
                                (Status::Cancelled, Some(reason.clone()))
                            }
                        };
                        if let Err(e) = timer
                            .acknowledge(
                                &o.owner,
                                &o.occurrence_id,
                                status,
                                Some(execution_id.to_string()),
                                error,
                            )
                            .await
                        {
                            eprintln!("timer terminal receipt: {e:#}");
                        }
                    }
                }
                if let Some(rid) = self.external_request_id.take() {
                    if let Err(e) =
                        super::acceptance::finish(&self.registry.home, &rid, &self.key, stored)
                    {
                        eprintln!("external terminal receipt: {e}");
                    }
                }
                self.stop |= self.registry.finish_round(&self.key);
                self.record_session_use();
                EventPayload::ExecutionFinished(ExecutionFinished {
                    execution_id,
                    outcome,
                })
            }
        };
        self.event(payload, None);
    }
    pub async fn run(mut self, mut rx: mpsc::Receiver<Command>) {
        let mut builder = self.builder.clone();
        builder.set_workspace(self.info.workspace.clone());
        builder.add_hook(super::workspace::WorkspaceHookBuilder::new(
            self.info.workspace.clone(),
        ));
        let snapshot = self.registry.plugins.snapshot();
        let engine = super::engine::build_engine_with_snapshot(
            fae_agent::FAEWorkflowMetadataLoader::with_home_dir(&self.registry.home),
            builder,
            self.registry.timer.clone(),
            self.registry.plugins.clone(),
            snapshot.clone(),
        )
        .await;
        let engine = match engine {
            Ok(engine) => engine,
            Err(error) => {
                if let Some(command) = rx.recv().await {
                    match command {
                        Command::Create { request, reply, .. } => {
                            let _ = reply.send(
                                ResponseMessage::error(
                                    &request,
                                    ResponseCode::InternalError,
                                    format!("Engine registration: {error:#}"),
                                )
                                .unwrap(),
                            );
                        }
                        Command::InternalStart { reply, .. } => {
                            let _ = reply.send(Err(ProtocolError::new(
                                "internal_error",
                                format!("{error:#}"),
                            )));
                        }
                        _ => {}
                    }
                }
                self.done.send_replace(Some(format!("{error:#}")));
                self.registry.remove(&self.key, &self.stream);
                return;
            }
        };
        let coordinator = SessionCoordinator::new(
            engine.engine.clone(),
            ContextData {
                user_info: UserInfo {
                    user_id: UserId::new(self.key.user.clone()).unwrap(),
                    name: None,
                },
                session_config: self.initial_config.take().unwrap(),
                memory_view: MemoryView::default(),
                latest_execution_view: None,
            },
        )
        .expect("validated session config");
        coordinator.set_data_source(Arc::new(fae_engine::SessionFileSource::new(
            &self.registry.home,
        )));
        let handle = coordinator.handle();
        let mut events = handle.subscribe();
        self.registry.bind_handle(&self.key, handle.clone());
        self.handle = Some(handle);
        self.coordinator = Some(coordinator);
        self.snapshot = Some(snapshot);
        self.engine = Some(engine);
        let mut clean_reply = None;
        loop {
            // Drain coordinator facts before accepting operations that depend on idle state.
            let command = tokio::select! {
                biased;
                event = events.recv() => match event {
                    Some(event) => Command::Control(event),
                    None => break,
                },
                command = rx.recv() => match command {
                    Some(command) => command,
                    None => break,
                },
            };
            match command {
                Command::Create {
                    request,
                    out,
                    reply,
                } => {
                    let summary = self.summary();
                    let response = match self.save_session(summary.clone(), self.name_pending) {
                        Ok(()) => ResponseMessage::success(
                            &request,
                            Some(self.handle().key().session_id),
                            "OK",
                            Some(ResponsePayload::SessionCreate(summary)),
                        ),
                        Err(error) => {
                            self.stop = true;
                            ResponseMessage::error(
                                &request,
                                response_code(&error),
                                error.to_string(),
                            )
                        }
                    }
                    .unwrap();
                    out.send(ServerFrame::Response(response.clone()));
                    let _ = reply.send(response);
                }
                Command::Request { request, out } => {
                    let session_id = self.handle().key().session_id;
                    let cache = self.registry.requests_for(&self.key.user);
                    let mut requests = cache.lock().await;
                    let content = serde_json::to_string(&request).unwrap();
                    let rid = request.request_id.as_ref().unwrap().to_string();
                    let result = match requests.get(&rid, &content) {
                        Ok(Some(response)) => {
                            drop(requests);
                            self.send_response(&request, &out, response).await;
                            continue;
                        }
                        Err(error) => Err(error),
                        Ok(None) => self.request(&request, &out).await,
                    };
                    let cleaned = matches!(&result, Ok(ResponsePayload::SessionClean(_)));
                    if matches!(
                        &result,
                        Ok(ResponsePayload::SessionExecutionSteer(_)
                            | ResponsePayload::SessionExecutionStop(ExecutionStopResult {
                                accepted: true,
                                ..
                            })
                            | ResponsePayload::SessionConversationClear(_)
                            | ResponsePayload::SessionConfigUpdate(_)
                            | ResponsePayload::SessionArchive(_))
                    ) {
                        self.record_session_use();
                    }
                    let response = match result {
                        Ok(data) => ResponseMessage::success(
                            &request,
                            Some(session_id.clone()),
                            "OK",
                            Some(data),
                        )
                        .unwrap(),
                        Err(error) => ResponseMessage::error(
                            &request,
                            response_code(&error),
                            error.to_string(),
                        )
                        .unwrap(),
                    };
                    if cleaned {
                        self.registry.mark_closing(&self.key);
                        requests.forget_session(&session_id);
                        clean_reply = Some((out, response));
                        rx.close();
                        break;
                    }
                    requests.push_for_session(rid, content, response.clone(), Some(session_id));
                    drop(requests);
                    // Subscribe queues its own response before replay.
                    if request.event != MessageEvent::Request(RequestEvent::SessionSubscribe)
                        || response.code != ResponseCode::Success
                    {
                        self.send_response(&request, &out, response).await;
                    }
                }
                Command::InternalStart {
                    input,
                    occurrence,
                    reply,
                } => {
                    self.timer_occurrence = Some(occurrence);
                    let config = self.summary().session_config;
                    let result = self
                        .start(
                            ExecutionSettings {
                                target: config.target,
                                workspace: config.workspace.root,
                                options: config.options,
                                definitions: vec![],
                            },
                            vec![ContentBlock::Text { text: input }],
                            None,
                        )
                        .await;
                    if result.is_err() {
                        self.stop = true;
                    }
                    let _ = reply.send(result);
                }
                Command::Control(event) => self.control_event(event).await,
                Command::CreatePlanDocument {
                    execution_id,
                    path,
                    reply,
                } => {
                    let _ = reply.send(self.create_plan_document(&execution_id, &path).await);
                }
                Command::Detach { lease } => {
                    self.subscribers.retain(|_, out| out.id != lease);
                    self.registry.detach(&self.key, &self.stream, &lease);
                }
                Command::Stop(reply) => {
                    self.stop = true;
                    self.stop_reply = reply;
                    if self.active().is_some() {
                        let _ = self.cancel("Service stopped").await;
                    }
                }
            }
            if self.stop && self.active().is_none() {
                break;
            }
        }
        if clean_reply.is_some() {
            while let Some(command) = rx.recv().await {
                if let Command::Request { request, out } = command {
                    out.send(ServerFrame::Response(
                        ResponseMessage::error(
                            &request,
                            ResponseCode::NotFound,
                            "Session was cleaned",
                        )
                        .unwrap(),
                    ));
                }
            }
            self.replay = Replay::new();
            self.thinking_replay = None;
            self.subscribers.clear();
            self.handle = None;
            self.coordinator = None;
        }
        let result = if let Some(engine) = self.engine {
            engine.engine.exit().await.map_err(anyhow::Error::from)
        } else {
            Ok(())
        };
        let _ = self.done.send(Some(
            result
                .as_ref()
                .err()
                .map(|e| format!("{e:#}"))
                .unwrap_or_default(),
        ));
        if let Some(reply) = self.stop_reply {
            let _ = reply.send(result);
        }
        self.registry.remove(&self.key, &self.stream);
        if let Some((out, response)) = clean_reply {
            out.send(ServerFrame::Response(response));
        }
    }
}

async fn remove_session_file(path: &Path) -> anyhow::Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(anyhow::Error::from(error).context(format!("remove {}", path.display()))),
    }
}
pub fn response_code(error: &ProtocolError) -> ResponseCode {
    match error.code.as_str() {
        "session_busy"
        | "round_not_active"
        | "invalid_state"
        | "resume_gap"
        | "request_id_conflict"
        | "request_conflict"
        | "cleanup_busy"
        | "session_binding_conflict" => ResponseCode::Conflict,
        "resume_expired" => ResponseCode::NotFound,
        "resource_exhausted" => ResponseCode::Unavailable,
        "storage_failed" => ResponseCode::StorageError,
        "unsupported_operation" => ResponseCode::BadRequest,
        "forbidden" => ResponseCode::Forbidden,
        "session_not_found" | "config_not_found" | "plan_not_found" => ResponseCode::NotFound,
        "invalid_message" | "invalid_workspace" | "invalid_session_id" => ResponseCode::BadRequest,
        _ => ResponseCode::InternalError,
    }
}
#[cfg(test)]
mod naming_tests {
    use super::name_from_query;

    #[test]
    fn initial_query_names_fit_sixty_columns() {
        let han = "中".repeat(30);
        let latin = "a".repeat(60);
        let mixed = format!("{}ab", "中".repeat(29));
        for prefix in [han, latin, mixed] {
            assert_eq!(name_from_query(&format!("{prefix}多")), Some(prefix));
        }
        let emoji = "👩‍💻".repeat(30);
        assert_eq!(name_from_query(&format!("{emoji}人")), Some(emoji));
        assert_eq!(
            name_from_query(" \t修复\nSession   命名 "),
            Some("修复 Session 命名".into())
        );
        assert_eq!(name_from_query(" \n\t"), None);
    }
}

pub async fn input_data(content: &Content) -> Result<fae_agent::AgentInput, ProtocolError> {
    let mut text = String::new();
    let mut images = vec![];
    for block in content {
        match block {
            ContentBlock::Text { text: part } => text.push_str(part),
            ContentBlock::Resource { resource } => {
                let path = resource
                    .uri
                    .strip_prefix("file://")
                    .unwrap_or(&resource.uri);
                if !path.starts_with("https://")
                    && !path.starts_with("http://")
                    && !path.starts_with("data:")
                {
                    if !std::path::Path::new(path).is_absolute() {
                        return Err(ProtocolError::new(
                            "invalid_message",
                            "Resource path must be absolute",
                        ));
                    }
                    tokio::fs::File::open(path)
                        .await
                        .map_err(|e| ProtocolError::new("invalid_message", e))?;
                }
                if resource.media_type.starts_with("image/") {
                    images.push(path.to_string());
                } else {
                    return Err(ProtocolError::new(
                        "invalid_message",
                        "Agent input supports text and image resources",
                    ));
                }
            }
            ContentBlock::Json { .. } => {
                return Err(ProtocolError::new(
                    "invalid_message",
                    "Agent input requires text or resources",
                ));
            }
        }
    }
    if text.trim().is_empty() && images.is_empty() {
        return Err(ProtocolError::new(
            "invalid_message",
            "Input cannot be empty",
        ));
    }
    Ok(fae_agent::AgentInput::text(text).with_images(images))
}
fn workflow_input(content: &Content) -> Result<serde_json::Value, ProtocolError> {
    match content.as_slice() {
        [ContentBlock::Json { value }] => Ok(value.clone()),
        _ => Err(ProtocolError::new(
            "invalid_message",
            "Workflow input requires one JSON block",
        )),
    }
}
pub async fn clean_session_data(
    runtime: &SessionRuntime,
    agent: &str,
    user: &str,
    session: &str,
) -> anyhow::Result<()> {
    let todos = TodoTool::with_host_dir(runtime.host_dir());
    let guard = todos.lock_for_cleanup(agent, user).await?;
    runtime.delete(agent, user, session).await?;
    guard.delete_state().await?;
    Ok(())
}

fn control_error(error: SessionControlError) -> ProtocolError {
    match error {
        SessionControlError::Conflict(message) => ProtocolError::new("session_busy", message),
        SessionControlError::NotFound(message) => ProtocolError::new("session_not_found", message),
        SessionControlError::Invalid(message) => ProtocolError::new("invalid_message", message),
    }
}
