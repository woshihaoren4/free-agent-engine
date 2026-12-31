use super::{
    connection::Outbound,
    session::{Actor, Command},
    workspace::SessionWorkspace,
};
use crate::{
    protocol::ProtocolError,
    session_host::{DefinitionTarget, LarkPrincipal, SessionFacts, StoredSessionSpec},
};
use fae_agent::{
    PlanTarget, SingleAgentPlanBuilder, SingleAgentSource,
    protocol::{Message, RequestPayload},
};
use fae_engine::StoredSessionConfig;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

mod management;
pub(super) use management::{DelegationServices, ServerAccessConfig};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StorageBinding {
    pub kind: String,
    pub target: String,
    pub user: String,
    pub session: String,
}
pub type Key = StorageBinding;

impl StorageBinding {
    pub fn logical(&self) -> fae_agent::SessionKey {
        fae_agent::SessionKey {
            user_id: fae_agent::UserId::new(self.user.clone()).expect("validated user"),
            session_id: fae_agent::SessionId::new(self.session.clone()).expect("validated session"),
        }
    }
}
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredLarkBinding {
    open: StoredSessionSpec,
    target_id: String,
}
pub struct Entry {
    pub handle: Option<fae_agent::SessionHandle>,
    pub coordinator: Option<Arc<fae_engine::SessionCoordinator>>,
    pub timer: bool,
    pub closed: tokio::sync::watch::Receiver<Option<String>>,
    pub key: Key,
    pub open: StoredSessionSpec,
    allow_sdk_access: bool,
    pub stream: String,
    pub tx: mpsc::Sender<Command>,
    pub leased: bool,
    pub leases: HashSet<String>,
    pub pending_admission: bool,
    pub admission_target: Option<String>,
    pub closing: bool,
    pub disconnected: Option<Instant>,
}
impl Entry {
    fn active(&self) -> bool {
        self.pending_admission
            || self
                .handle
                .as_ref()
                .is_some_and(|handle| handle.read_summary().active_execution.is_some())
    }
    fn uses_target(&self, target: &str) -> bool {
        self.admission_target.as_deref() == Some(target)
            || self
                .handle
                .as_ref()
                .and_then(|handle| handle.execution(None).ok())
                .is_some_and(|execution| match execution.target {
                    PlanTarget::Agent { agent_id } => agent_id == target,
                    PlanTarget::Workflow { workflow_id } => workflow_id == target,
                    PlanTarget::PluginPlan { plan_id, .. } => plan_id == target,
                })
    }
}
#[derive(Default)]
pub struct State {
    pub entries: HashMap<fae_agent::SessionKey, Entry>,
    pub cleaning: HashSet<(String, String)>,
    pub stopping: bool,
}
pub struct Registry {
    pub boundary_results: Arc<Mutex<HashMap<String, (std::time::Instant, fae_agent::Ctx)>>>,
    engine: tokio::sync::Mutex<
        Vec<(
            Arc<fae_agent::plugin::PluginSnapshot>,
            fae_engine::EngineAdapters,
        )>,
    >,
    requests: Mutex<HashMap<String, Arc<tokio::sync::Mutex<super::replay::Requests>>>>,
    run_requests: Mutex<HashMap<String, Arc<tokio::sync::Mutex<super::replay::Requests>>>>,
    management_open: tokio::sync::Mutex<()>,
    callback_parents: Mutex<HashSet<Key>>,
    admin_user_ids: HashSet<String>,
    pub(super) delegation_services: Arc<management::DelegationServices>,
    pub home: PathBuf,
    pub instance: String,
    pub state: Mutex<State>,
    pub timer: Option<fae_engine::TimerHandle>,
    pub plugins: Arc<fae_agent::plugin::PluginManager>,
}
impl Registry {
    pub fn requests_for(&self, user: &str) -> Arc<tokio::sync::Mutex<super::replay::Requests>> {
        self.requests
            .lock()
            .unwrap()
            .entry(user.into())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(super::replay::Requests::new())))
            .clone()
    }
    pub fn bind_coordinator(&self, key: &Key, coordinator: Arc<fae_engine::SessionCoordinator>) {
        if let Some(entry) = self.state.lock().unwrap().entries.get_mut(&key.logical()) {
            entry.handle = Some(coordinator.handle());
            entry.coordinator = Some(coordinator);
        }
    }
    pub fn keep_open(&self, key: &Key) {
        if let Some(entry) = self.state.lock().unwrap().entries.get_mut(&key.logical()) {
            entry.closing = false;
        }
    }
    pub fn new(home: PathBuf, instance: String) -> Arc<Self> {
        Arc::new(Self {
            boundary_results: Arc::new(Mutex::new(HashMap::new())),
            engine: tokio::sync::Mutex::new(Vec::new()),
            requests: Mutex::new(HashMap::new()),
            run_requests: Mutex::new(HashMap::new()),
            management_open: tokio::sync::Mutex::new(()),
            callback_parents: Mutex::new(HashSet::new()),
            admin_user_ids: HashSet::new(),
            delegation_services: Arc::default(),
            plugins: Arc::new(fae_agent::plugin::PluginManager::new(home.clone())),
            home,
            instance,
            state: Mutex::new(State::default()),
            timer: None,
        })
    }
    pub(super) fn with_timer(
        home: PathBuf,
        instance: String,
        timer: fae_engine::TimerHandle,
        access: ServerAccessConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            boundary_results: Arc::new(Mutex::new(HashMap::new())),
            engine: tokio::sync::Mutex::new(Vec::new()),
            requests: Mutex::new(HashMap::new()),
            run_requests: Mutex::new(HashMap::new()),
            management_open: tokio::sync::Mutex::new(()),
            callback_parents: Mutex::new(HashSet::new()),
            admin_user_ids: access.admin_user_ids,
            delegation_services: Arc::new(access.delegation_services),
            plugins: Arc::new(fae_agent::plugin::PluginManager::new(home.clone())),
            home,
            instance,
            state: Mutex::new(State::default()),
            timer: Some(timer),
        })
    }
    pub async fn current_engine(self: &Arc<Self>) -> anyhow::Result<fae_engine::EngineAdapters> {
        let snapshot = self.plugins.snapshot();
        let mut current = self.engine.lock().await;
        if let Some((_, adapters)) = current.iter().find(|(s, _)| Arc::ptr_eq(s, &snapshot)) {
            return Ok(adapters.clone());
        }
        let adapters = self.build_generation(snapshot.clone()).await?;
        current.push((snapshot, adapters.clone()));
        if current.len() > 2 {
            current.remove(0);
        }
        Ok(adapters)
    }
    async fn build_generation(
        self: &Arc<Self>,
        snapshot: Arc<fae_agent::plugin::PluginSnapshot>,
    ) -> anyhow::Result<fae_engine::EngineAdapters> {
        super::engine::build_engine_with_snapshot(
            fae_agent::FAEWorkflowMetadataLoader::with_home_dir(&self.home),
            SingleAgentPlanBuilder::with_home_dir(&self.home),
            self.timer.clone(),
            self.plugins.clone(),
            snapshot,
            self.session_runtime(),
        )
        .await
    }
    pub async fn initialize_engine(self: &Arc<Self>) -> anyhow::Result<()> {
        self.current_engine().await?;
        let weak = Arc::downgrade(self);
        self.plugins.set_snapshot_publisher(move |snapshot| {
            let weak = weak.clone();
            Box::pin(async move {
                let registry = weak
                    .upgrade()
                    .ok_or_else(|| anyhow::anyhow!("Host is stopped"))?;
                let adapters = registry.build_generation(snapshot.clone()).await?;
                let mut current = registry.engine.lock().await;
                current.push((snapshot, adapters));
                if current.len() > 2 {
                    current.remove(0);
                }
                Ok(())
            })
        });
        Ok(())
    }
    fn persist_lark_binding(
        &self,
        open: &StoredSessionSpec,
        key: &Key,
    ) -> Result<(), ProtocolError> {
        let Some(binding) = &open.binding else {
            return Ok(());
        };
        if binding.session_mapping_version != 2 {
            return Ok(());
        }
        let check = || -> anyhow::Result<()> {
            anyhow::ensure!(
                crate::lark::identity::owns_session(binding, &key.session),
                "Thread/session mismatch"
            );
            let path = self.lark_binding_path(key);
            std::fs::create_dir_all(path.parent().unwrap())?;
            let mut proposed = open.clone();
            proposed.resume = None;
            proposed.session_id = Some(key.session.clone());
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let saved: StoredLarkBinding = serde_json::from_slice(&bytes)?;
                    anyhow::ensure!(
                        saved.open.binding == proposed.binding
                            && saved.target_id == key.target
                            && serde_json::to_value(&saved.open.target)?
                                == serde_json::to_value(&proposed.target)?,
                        "Session binding cannot change"
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            super::lifecycle::atomic_write(
                &path,
                &serde_json::to_vec(&StoredLarkBinding {
                    open: proposed,
                    target_id: key.target.clone(),
                })?,
                true,
            )?;
            Ok(())
        };
        check().map_err(|e| ProtocolError::new("session_binding_conflict", e))
    }
    pub fn lark_binding_path(&self, key: &Key) -> PathBuf {
        let id =
            crate::lark::identity::hash(&["fae-lark-service-binding-v2", &key.user, &key.session]);
        self.home
            .join("lark/service-bindings")
            .join(format!("{id}.json"))
    }
    pub fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().unwrap();
        (
            state.entries.len(),
            state.entries.values().filter(|e| e.active()).count(),
        )
    }
    pub fn reserve_round(&self, key: &Key) -> Result<(), ProtocolError> {
        let mut state = self.state.lock().unwrap();
        if state.entries.get(&key.logical()).is_some_and(Entry::active) {
            return Err(ProtocolError::new("session_busy", "Execution is active"));
        }
        if state.stopping || state.entries.values().filter(|e| e.active()).count() >= 8 {
            return Err(ProtocolError::new(
                "resource_exhausted",
                "At most 8 executions can run; service may be stopping",
            ));
        }
        if state
            .cleaning
            .contains(&(key.target.clone(), key.user.clone()))
        {
            return Err(ProtocolError::new(
                "cleanup_busy",
                "Agent/user data is being cleaned",
            ));
        }
        let entry = state
            .entries
            .get_mut(&key.logical())
            .ok_or_else(|| ProtocolError::new("session_not_found", "Session expired"))?;
        if entry.active() {
            return Err(ProtocolError::new("session_busy", "Execution is active"));
        }
        entry.pending_admission = true;
        entry.admission_target = Some(key.target.clone());
        Ok(())
    }
    pub fn finish_round(&self, key: &Key) -> bool {
        if let Some(entry) = self.state.lock().unwrap().entries.get_mut(&key.logical()) {
            let close = entry.timer && !entry.leased;
            entry.pending_admission = false;
            entry.admission_target = None;
            entry.timer = false;
            entry.closing |= close;
            if !entry.leased {
                entry.disconnected = Some(Instant::now());
            }
            return close;
        }
        false
    }
    pub fn remove(&self, key: &Key, stream: &str) {
        let mut state = self.state.lock().unwrap();
        if state
            .entries
            .get(&key.logical())
            .is_some_and(|entry| entry.stream == stream)
        {
            state.entries.remove(&key.logical());
        }
    }
    pub fn mark_closing(&self, key: &Key) {
        if let Some(entry) = self.state.lock().unwrap().entries.get_mut(&key.logical()) {
            entry.closing = true;
        }
    }
    pub fn subscribed(&self, key: &Key, lease: &str) {
        if let Some(entry) = self.state.lock().unwrap().entries.get_mut(&key.logical()) {
            entry.leases.insert(lease.into());
            entry.leased = true;
            entry.disconnected = None;
        }
    }
    pub fn detach(&self, key: &Key, stream: &str, lease: &str) {
        if let Some(entry) = self
            .state
            .lock()
            .unwrap()
            .entries
            .get_mut(&key.logical())
            .filter(|e| e.stream == stream)
        {
            entry.leases.remove(lease);
            entry.leased = !entry.leases.is_empty();
            if !entry.leased {
                entry.disconnected = Some(Instant::now());
            }
        }
    }
    pub fn lookup(
        &self,
        sid: &str,
        principal: Option<&LarkPrincipal>,
    ) -> Result<(Key, mpsc::Sender<Command>), ProtocolError> {
        let state = self.state.lock().unwrap();
        let mut matches = state.entries.values().filter(|entry| {
            entry.key.session == sid
                && !entry.closing
                && match principal {
                    Some(p) => entry.open.binding.as_ref() == Some(p),
                    None => entry.allow_sdk_access && entry.open.binding.is_none(),
                }
        });
        let entry = matches
            .next()
            .ok_or_else(|| ProtocolError::new("session_not_found", "Session does not exist"))?;
        if matches.next().is_some() {
            return Err(ProtocolError::new(
                "session_binding_conflict",
                "Ambiguous session identity",
            ));
        }
        Ok((entry.key.clone(), entry.tx.clone()))
    }
    pub async fn create(
        self: &Arc<Self>,
        request: Message,
        principal: Option<LarkPrincipal>,
        out: Outbound,
        tui_session_route: bool,
    ) -> Result<(Key, mpsc::Sender<Command>), ProtocolError> {
        let RequestPayload::SessionCreate(create) = request
            .as_request()
            .map_err(|e| ProtocolError::new("invalid_message", e))?
        else {
            return Err(ProtocolError::new(
                "invalid_message",
                "Expected session/create",
            ));
        };
        // Only the dedicated local Agent TUI route opens or creates the fixed ID.
        // Agent config and session storage are not sources of session identity.
        let open_tui_default = tui_session_route
            && principal.is_none()
            && matches!(&create.target, PlanTarget::Agent { .. });
        let explicit_id = create.session_id.as_ref();
        if explicit_id.is_some()
            && (tui_session_route
                || principal.is_some()
                || !matches!(&create.target, PlanTarget::Agent { .. }))
        {
            return Err(ProtocolError::new(
                "unsupported_operation",
                "An explicit session ID requires an Agent on the public session route",
            ));
        }
        let open_or_create = open_tui_default || explicit_id.is_some();
        let builder = SingleAgentPlanBuilder::with_home_dir(&self.home);
        let (target, user, model, definition) = match &create.target {
            PlanTarget::Agent { agent_id } => {
                let source = SingleAgentSource::AgentId(agent_id.clone());
                let (config, _) = builder
                    .load_config(&source)
                    .await
                    .map_err(|e| ProtocolError::new("config_not_found", e))?;
                (
                    config.agent.name.clone(),
                    principal
                        .as_ref()
                        .map(|p| p.user_id.clone())
                        .unwrap_or(config.agent.user_id),
                    config.model.model,
                    DefinitionTarget::Agent { source },
                )
            }
            PlanTarget::Workflow { workflow_id } => (
                workflow_id.clone(),
                fae_agent::DEFAULT_USER_ID.into(),
                "workflow".into(),
                DefinitionTarget::Workflow {
                    workflow_id: workflow_id.clone(),
                    input: serde_json::Value::Null,
                },
            ),
            PlanTarget::PluginPlan { plan_id, config } => {
                let snapshot = self.plugins.snapshot();
                if !snapshot.nodes.values().any(|node| node.members.iter().any(|member| member.declaration.mounts.iter().any(|mount| matches!(mount, fae_agent::plugin::PluginMount::Plan { id, .. } if id == plan_id)))) {
                    return Err(ProtocolError::new("plan_not_found", plan_id));
                }
                if principal.is_some() {
                    return Err(ProtocolError::new(
                        "forbidden",
                        "Lark sessions require an Agent target",
                    ));
                }
                (
                    plan_id.clone(),
                    fae_agent::DEFAULT_USER_ID.into(),
                    "plugin".into(),
                    DefinitionTarget::PluginPlan {
                        plan_id: plan_id.clone(),
                        config: config.clone(),
                    },
                )
            }
        };
        let cache = self.requests_for(&user);
        let mut requests = cache.lock().await;
        let content = serde_json::to_string(&request).unwrap();
        let rid = request.request_id.as_ref().unwrap().to_string();
        if let Some(response) = requests.get(&rid, &content)? {
            let sid = response
                .session
                .as_ref()
                .map(|s| &s.session_id)
                .ok_or_else(|| {
                    ProtocolError::new("session_not_found", "Cached session is unavailable")
                })?;
            let entry = self.lookup(sid.as_str(), principal.as_ref())?;
            out.send(fae_agent::protocol::ServerFrame::Response(response));
            return Ok(entry);
        }
        let session = principal
            .as_ref()
            .map(crate::lark::identity::session_id)
            .or_else(|| open_tui_default.then(|| "default".to_owned()))
            .or_else(|| explicit_id.map(ToString::to_string))
            .unwrap_or_else(wd_tools::uuid::v4);
        let key = Key {
            kind: match create.target {
                PlanTarget::Agent { .. } => "agent",
                PlanTarget::Workflow { .. } => "workflow",
                PlanTarget::PluginPlan { .. } => "plugin_plan",
            }
            .into(),
            target: target.clone(),
            user: user.clone(),
            session: session.clone(),
        };
        SessionRuntimeCheck::validate(&self.home, &key)?;
        if open_or_create {
            let existing = {
                let state = self.state.lock().unwrap();
                state
                    .entries
                    .values()
                    .find(|entry| {
                        entry.key.session == session
                            && entry.allow_sdk_access
                            && entry.open.binding.is_none()
                    })
                    .map(|entry| {
                        if entry.key != key || entry.closing {
                            return Err(ProtocolError::new(
                                "session_binding_conflict",
                                "Session is closing or belongs to another target or user",
                            ));
                        }
                        let handle = entry.handle.as_ref().ok_or_else(|| {
                            ProtocolError::new("session_not_found", "Session is still starting")
                        })?;
                        Ok((handle.clone(), entry.tx.clone()))
                    })
                    .transpose()?
            };
            if let Some((handle, tx)) = existing {
                use fae_agent::protocol::{ResponseMessage, ResponsePayload, ServerFrame};
                let summary = handle.read_summary();
                let response = ResponseMessage::success(
                    &request,
                    Some(handle.key().session_id),
                    "OK",
                    Some(ResponsePayload::SessionCreate(summary)),
                )
                .map_err(|e| ProtocolError::new("internal_error", e))?;
                out.send(ServerFrame::Response(response.clone()));
                requests.push(rid, content, response);
                return Ok((key, tx));
            }
        }
        let store = SessionWorkspace::new(&self.home, &key)?;
        let saved = fae_engine::SessionRuntime::with_host_dir(&self.home)
            .read_session_entry(&key.target, &key.user, &key.session)
            .map_err(|e| ProtocolError::new("storage_failed", e))?;
        if principal.is_none()
            && saved
                .as_ref()
                .is_some_and(|entry| entry.internal_channel.is_some())
        {
            return Err(ProtocolError::new(
                "session_not_found",
                "Session does not exist",
            ));
        }
        if let Some(entry) = &saved
            && entry
                .owner
                .as_ref()
                .is_some_and(|owner| owner.id() != key.target || owner != &key.owner())
        {
            return Err(ProtocolError::new(
                "session_binding_conflict",
                "Saved session belongs to another target",
            ));
        }
        let workspace = store.resolve(
            create.workspace.as_deref().map(std::path::Path::new),
            saved
                .as_ref()
                .map(|entry| std::path::Path::new(&entry.summary.session_config.workspace.root))
                .filter(|path| !path.as_os_str().is_empty()),
        )?;
        let open = StoredSessionSpec {
            target: definition.clone(),
            session_id: Some(session.clone()),
            workspace: Some(workspace.clone()),
            binding: principal.clone(),
            resume: None,
        };
        let origin = if tui_session_route {
            fae_agent::SessionOrigin::Tui
        } else {
            fae_agent::SessionOrigin::Sdk
        };
        let saved = saved.map(|entry| StoredSessionConfig::Snapshot(Box::new(entry)));
        let tx =
            self.register_actor(key.clone(), open, model, create, saved, origin, None, true)?;
        let (reply, completed) = oneshot::channel();
        tx.send(Command::Create {
            request,
            out,
            reply,
        })
        .await
        .map_err(|e| ProtocolError::new("internal_error", e))?;
        let response = completed
            .await
            .map_err(|e| ProtocolError::new("internal_error", e))?;
        requests.push(rid, content, response);
        Ok((key, tx))
    }

    fn register_actor(
        self: &Arc<Self>,
        key: Key,
        open: StoredSessionSpec,
        model: String,
        create: &fae_agent::protocol::SessionCreateRequest,
        saved: Option<StoredSessionConfig>,
        origin: fae_agent::SessionOrigin,
        internal_channel: Option<fae_agent::SessionChannelAccess>,
        allow_sdk_access: bool,
    ) -> Result<mpsc::Sender<Command>, ProtocolError> {
        let stream = wd_tools::uuid::v4();
        let (tx, rx) = mpsc::channel(512);
        let (done, closed) = tokio::sync::watch::channel(None);
        let workspace = open.workspace.clone().expect("resolved session workspace");
        let definition = open.target.clone();
        let principal = open.binding.clone();
        {
            let mut state = self.state.lock().unwrap();
            if state.stopping || state.entries.len() >= 32 {
                return Err(ProtocolError::new(
                    "resource_exhausted",
                    "At most 32 sessions may be retained",
                ));
            }
            if state.entries.values().any(|e| {
                e.key.session == key.session
                    && (e.key.user == key.user
                        || (create.session_id.is_some()
                            && origin != fae_agent::SessionOrigin::SessionTool
                            && principal.is_none()
                            && e.open.binding.is_none()))
            }) {
                return Err(ProtocolError::new(
                    "session_binding_conflict",
                    "Session already exists; use get",
                ));
            }
            self.persist_lark_binding(&open, &key)?;
            state.entries.insert(
                key.logical(),
                Entry {
                    handle: None,
                    coordinator: None,
                    timer: false,
                    closed,
                    key: key.clone(),
                    open,
                    allow_sdk_access,
                    stream: stream.clone(),
                    tx: tx.clone(),
                    leased: false,
                    leases: HashSet::new(),
                    pending_admission: false,
                    admission_target: None,
                    closing: false,
                    disconnected: Some(Instant::now()),
                },
            );
        }
        let info = SessionFacts {
            target_id: key.target.clone(),
            name: create.name.clone(),
            user_id: key.user.clone(),
            model,
            session_id: key.session.clone(),
            workspace,
        };
        let mut actor = Actor::new(
            self.clone(),
            key.clone(),
            stream,
            definition,
            info,
            SingleAgentPlanBuilder::with_home_dir(&self.home),
            tx.clone(),
            done,
        );
        actor.configure(create, saved);
        actor.set_origin(origin);
        actor.set_internal_channel(internal_channel);
        if let Some(binding) = principal {
            actor.bind_lark_environment(binding);
        }
        tokio::spawn(actor.run(rx));
        Ok(tx)
    }
    pub fn timer_capacity(&self) -> bool {
        let state = self.state.lock().unwrap();
        !state.stopping
            && state.entries.len() < 32
            && state.entries.values().filter(|e| e.active()).count() < 8
            && state
                .entries
                .values()
                .filter(|e| e.active() && e.timer)
                .count()
                < fae_engine::TIMER_CONCURRENT_LIMIT
    }
    pub async fn open_internal_agent(
        self: &Arc<Self>,
        occurrence: fae_agent::TimerOccurrence,
    ) -> Result<String, ProtocolError> {
        let binding = &occurrence.execution_binding;
        if binding.owner != occurrence.owner
            || !binding.workspace.is_absolute()
            || !binding.workspace.is_dir()
        {
            return Err(ProtocolError::new(
                "invalid_workspace",
                "Timer execution binding is invalid",
            ));
        }
        if let SingleAgentSource::Paths { config, prompt } = &binding.source {
            if !config.is_absolute() || !prompt.is_absolute() {
                return Err(ProtocolError::new(
                    "config_not_found",
                    "Timer source paths must be absolute",
                ));
            }
        }
        let mut builder = SingleAgentPlanBuilder::with_home_dir(&self.home);
        builder.set_workspace(binding.workspace.clone());
        let (config, _) = builder
            .load_config(&binding.source)
            .await
            .map_err(|e| ProtocolError::new("config_not_found", e))?;
        if config.agent.name != occurrence.owner.agent_id {
            return Err(ProtocolError::new(
                "agent_binding_conflict",
                "Timer agent was renamed",
            ));
        }
        let key = Key {
            kind: "agent".into(),
            target: occurrence.owner.agent_id.clone(),
            user: occurrence.owner.user_id.clone(),
            session: occurrence.session_id.clone(),
        };
        SessionRuntimeCheck::validate(&self.home, &key)?;
        let target = DefinitionTarget::Agent {
            source: binding.source.clone(),
        };
        let open = StoredSessionSpec {
            target: target.clone(),
            workspace: Some(binding.workspace.clone()),
            session_id: Some(key.session.clone()),
            resume: None,
            binding: None,
        };
        let stream = wd_tools::uuid::v4();
        let (tx, rx) = mpsc::channel(512);
        let (done, closed) = tokio::sync::watch::channel(None);
        {
            let mut state = self.state.lock().unwrap();
            if state.stopping
                || state.entries.len() >= 32
                || state.entries.values().filter(|e| e.active()).count() >= 8
                || state
                    .entries
                    .values()
                    .filter(|e| e.active() && e.timer)
                    .count()
                    >= fae_engine::TIMER_CONCURRENT_LIMIT
                || state
                    .cleaning
                    .contains(&(key.target.clone(), key.user.clone()))
            {
                return Err(ProtocolError::new(
                    "resource_exhausted",
                    "Timer is waiting for service capacity",
                ));
            }
            if state.entries.contains_key(&key.logical()) {
                return Err(ProtocolError::new(
                    "session_binding_conflict",
                    "Timer session already exists",
                ));
            }
            state.entries.insert(
                key.logical(),
                Entry {
                    handle: None,
                    coordinator: None,
                    timer: true,
                    closed,
                    key: key.clone(),
                    open,
                    allow_sdk_access: true,
                    stream: stream.clone(),
                    tx: tx.clone(),
                    leased: false,
                    leases: HashSet::new(),
                    pending_admission: true,
                    admission_target: Some(key.target.clone()),
                    closing: false,
                    disconnected: None,
                },
            );
        }
        let info = SessionFacts {
            target_id: key.target.clone(),
            name: String::new(),
            user_id: key.user.clone(),
            model: config.model.model,
            session_id: key.session.clone(),
            workspace: binding.workspace.clone(),
        };
        let mut actor = Actor::new(
            self.clone(),
            key,
            stream,
            target,
            info,
            builder,
            tx.clone(),
            done,
        );
        actor.reserve_internal_round();
        tokio::spawn(actor.run(rx));
        let (reply, result) = oneshot::channel();
        tx.send(Command::InternalStart {
            input: occurrence.input.clone(),
            occurrence,
            reply,
        })
        .await
        .map_err(|e| ProtocolError::new("internal_error", e))?;
        result
            .await
            .map_err(|e| ProtocolError::new("internal_error", e))?
    }
    pub fn begin_clean(&self, key: &Key) -> Result<(), ProtocolError> {
        let mut state = self.state.lock().unwrap();
        let group = (key.target.clone(), key.user.clone());
        if state.cleaning.contains(&group)
            || state
                .entries
                .values()
                .any(|e| e.key.user == key.user && e.active() && e.uses_target(&key.target))
        {
            return Err(ProtocolError::new(
                "cleanup_busy",
                "Agent/user has active executions",
            ));
        }
        state.cleaning.insert(group);
        Ok(())
    }
    pub fn end_clean(&self, key: &Key) {
        self.state
            .lock()
            .unwrap()
            .cleaning
            .remove(&(key.target.clone(), key.user.clone()));
    }
    pub async fn reap(&self) {
        let expired = {
            let mut state = self.state.lock().unwrap();
            state
                .entries
                .values_mut()
                .filter(|e| {
                    !e.leased
                        && !e.active()
                        && !e.closing
                        && e.disconnected
                            .is_some_and(|t| t.elapsed() >= Duration::from_secs(1800))
                })
                .map(|e| {
                    e.closing = true;
                    e.tx.clone()
                })
                .collect::<Vec<_>>()
        };
        for tx in expired {
            let _ = tx.send(Command::Stop(None)).await;
        }
    }
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        let contexts: Vec<_> = self
            .boundary_results
            .lock()
            .unwrap()
            .drain()
            .map(|(_, (_, ctx))| ctx)
            .collect();
        for ctx in contexts {
            fae_agent::plugin::leases::close_owned(&ctx, true).await;
        }
        let entries = {
            let mut state = self.state.lock().unwrap();
            state.stopping = true;
            state
                .entries
                .values()
                .map(|e| (e.tx.clone(), e.closed.clone()))
                .collect::<Vec<_>>()
        };
        let mut completions = vec![];
        for (tx, closed) in entries {
            let _ = tx.send(Command::Stop(None)).await;
            completions.push(closed);
        }
        for mut closed in completions {
            loop {
                if let Some(error) = closed.borrow().clone() {
                    anyhow::ensure!(error.is_empty(), "session cleanup failed: {error}");
                    break;
                }
                closed.changed().await?;
            }
        }
        Ok(())
    }
}
struct SessionRuntimeCheck;
impl SessionRuntimeCheck {
    fn validate(home: &std::path::Path, key: &Key) -> Result<(), ProtocolError> {
        fae_engine::SessionRuntime::with_host_dir(home)
            .session_path(&key.target, &key.user, &key.session)
            .map(|_| ())
            .map_err(|e| ProtocolError::new("invalid_session_id", e))
    }
}
