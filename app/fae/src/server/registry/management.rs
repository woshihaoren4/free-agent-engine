use super::*;
use crate::lark::{config::Config, identity};
use crate::protocol::ProtocolError;
use fae_agent::{protocol::*, *};
use fae_engine::{
    SessionAccess, SessionCatalogEntry, SessionDirectoryEntry, SessionManagementHost,
    SessionRuntime,
};
use sha2::{Digest, Sha256};
use std::path::Path;

mod callbacks;
mod delegation;
pub(in crate::server) use delegation::DelegationServices;

type Result<T, E = ProtocolError> = std::result::Result<T, E>;

#[derive(Default, serde::Deserialize)]
pub(in crate::server) struct ServerAccessConfig {
    #[serde(default)]
    pub(super) admin_user_ids: HashSet<String>,
    #[serde(default)]
    pub(super) delegation_services: DelegationServices,
}

impl ServerAccessConfig {
    pub(in crate::server) fn load(home: &Path) -> anyhow::Result<Self> {
        let path = home.join("server.conf");
        match std::fs::read(&path) {
            Ok(bytes) => {
                use anyhow::Context;
                let config: Self = serde_json::from_slice(&bytes)
                    .with_context(|| format!("Read {}", path.display()))?;
                for user in &config.admin_user_ids {
                    UserId::new(user.clone())
                        .with_context(|| format!("Invalid administrator in {}", path.display()))?;
                }
                config
                    .delegation_services
                    .validate()
                    .with_context(|| format!("Read {}", path.display()))?;
                Ok(config)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }
}

fn storage(error: impl std::fmt::Display) -> ProtocolError {
    ProtocolError::new("storage_failed", error)
}

fn missing() -> ProtocolError {
    ProtocolError::new("session_not_found", "Session does not exist")
}

fn conflict() -> ProtocolError {
    ProtocolError::new(
        "session_binding_conflict",
        "Multiple sessions match; provide agent_id or the owning target",
    )
}

fn target_for(owner: &SessionOwner) -> PlanTarget {
    match owner {
        SessionOwner::Agent { agent_id } => PlanTarget::Agent {
            agent_id: agent_id.clone(),
        },
        SessionOwner::Workflow { workflow_id } => PlanTarget::Workflow {
            workflow_id: workflow_id.clone(),
        },
        SessionOwner::PluginPlan { plan_id } => PlanTarget::PluginPlan {
            plan_id: plan_id.clone(),
            config: serde_json::json!({}),
        },
    }
}

impl StorageBinding {
    fn from_owner(owner: &SessionOwner, user: &UserId, session: &SessionId) -> Self {
        let kind = match owner {
            SessionOwner::Agent { .. } => "agent",
            SessionOwner::Workflow { .. } => "workflow",
            SessionOwner::PluginPlan { .. } => "plugin_plan",
        };
        Self {
            kind: kind.into(),
            target: owner.id().into(),
            user: user.to_string(),
            session: session.to_string(),
        }
    }

    pub(in crate::server) fn owner(&self) -> SessionOwner {
        match self.kind.as_str() {
            "workflow" => SessionOwner::Workflow {
                workflow_id: self.target.clone(),
            },
            "plugin_plan" => SessionOwner::PluginPlan {
                plan_id: self.target.clone(),
            },
            _ => SessionOwner::Agent {
                agent_id: self.target.clone(),
            },
        }
    }
}

struct LocatedSession {
    key: Key,
    snapshot: Option<SessionCatalogEntry>,
    actor: Option<mpsc::Sender<Command>>,
}

impl Registry {
    pub(in crate::server) fn session_runtime(self: &Arc<Self>) -> SessionRuntime {
        let host: Arc<dyn SessionManagementHost> = self.clone();
        SessionRuntime::with_host_dir(&self.home).with_management_host(Arc::downgrade(&host))
    }

    pub(in crate::server) fn is_admin(&self, user_id: &str) -> bool {
        self.admin_user_ids.contains(user_id)
    }

    pub(in crate::server) async fn access_for_owner(
        &self,
        owner: SessionOwner,
        principal: Option<&LarkPrincipal>,
        origin: SessionOrigin,
        legacy: bool,
    ) -> Result<SessionAccess, ProtocolError> {
        let mut caller = DEFAULT_USER_ID.to_owned();
        let resolved = if let SessionOwner::Agent { agent_id } = &owner {
            fae_agent::plugin::validate_definition_id(agent_id)
                .map_err(|e| ProtocolError::new("invalid_message", e))?;
            if let Some(principal) = principal {
                let config =
                    Config::load(&self.home).map_err(|e| ProtocolError::new("forbidden", e))?;
                identity::validate_catalog(&config, principal, &target_for(&owner))
                    .map_err(|e| ProtocolError::new("forbidden", e))?;
                if config
                    .user_id_whitelist
                    .as_ref()
                    .is_some_and(|users| !users.contains(&principal.user_id))
                {
                    return Err(ProtocolError::new("forbidden", "权限不足"));
                }
            }
            let builder = SingleAgentPlanBuilder::with_home_dir(&self.home);
            let (config, _) = builder
                .load_config(&SingleAgentSource::AgentId(agent_id.clone()))
                .await
                .map_err(|e| ProtocolError::new("config_not_found", e))?;
            caller = config.agent.user_id;
            SessionOwner::Agent {
                agent_id: config.agent.name,
            }
        } else {
            fae_agent::plugin::validate_definition_id(owner.id())
                .map_err(|e| ProtocolError::new("invalid_message", e))?;
            if principal.is_some() {
                return Err(ProtocolError::new(
                    "forbidden",
                    "Lark sessions require an Agent target",
                ));
            }
            owner
        };
        let user = principal.map_or(caller, |p| p.user_id.clone());
        Ok(SessionAccess {
            metadata_admin: !legacy && principal.is_some() && self.is_admin(&user),
            legacy_lark_directory: legacy && principal.is_some(),
            user_id: UserId::new(user).map_err(|e| ProtocolError::new("invalid_message", e))?,
            owner: Some(resolved),
            channel: principal.map(|p| SessionChannelAccess {
                app_id: p.app_id.clone(),
                tenant_key: p.tenant_key.clone(),
                chat_type: p.chat_type.clone(),
                chat_id: p.chat_id.clone(),
                thread_id: if legacy {
                    String::new()
                } else {
                    p.thread_id.clone()
                },
            }),
            origin,
            workspace: None,
            inherited_workspace: None,
            request_id: None,
            run_fingerprint: None,
            expected_execution: None,
            ancestor_agents: Vec::new(),
            delegation: None,
        })
    }

    pub(in crate::server) async fn external_run_access(
        &self,
        run: &SessionRunRequest,
        principal: Option<&LarkPrincipal>,
        origin: SessionOrigin,
        request_id: RequestId,
    ) -> Result<SessionAccess, ProtocolError> {
        if principal.is_some() {
            return Err(ProtocolError::new(
                "forbidden",
                "Lark execution requires a gateway topic binding",
            ));
        }
        let mut access = if let Some(agent_id) = &run.agent_id {
            self.access_for_owner(
                SessionOwner::Agent {
                    agent_id: agent_id.clone(),
                },
                None,
                origin,
                false,
            )
            .await?
        } else {
            let builder = SingleAgentPlanBuilder::with_home_dir(&self.home);
            let user = builder
                .load_config(&SingleAgentSource::AgentId("fae".into()))
                .await
                .map(|(config, _)| config.agent.user_id)
                .unwrap_or_else(|_| DEFAULT_USER_ID.into());
            SessionAccess {
                user_id: UserId::new(user).map_err(|e| ProtocolError::new("invalid_message", e))?,
                metadata_admin: false,
                legacy_lark_directory: false,
                owner: None,
                channel: None,
                origin,
                workspace: None,
                inherited_workspace: None,
                request_id: None,
                run_fingerprint: None,
                expected_execution: None,
                ancestor_agents: Vec::new(),
                delegation: None,
            }
        };
        access.request_id = Some(request_id);
        Ok(access)
    }

    fn locate(
        &self,
        access: &SessionAccess,
        session: &SessionId,
        only_agents: bool,
    ) -> Result<LocatedSession, ProtocolError> {
        let online = self
            .state
            .lock()
            .unwrap()
            .entries
            .get(&SessionKey {
                user_id: access.user_id.clone(),
                session_id: session.clone(),
            })
            .map(|entry| {
                (
                    entry.key.clone(),
                    entry.coordinator.clone(),
                    entry.tx.clone(),
                    entry.closing,
                )
            });
        if let Some((key, coordinator, actor, closing)) = online {
            if (only_agents && key.kind != "agent")
                || access
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owner != &key.owner())
            {
                return Err(missing());
            }
            if closing {
                return Err(ProtocolError::new("session_busy", "Session is closing"));
            }
            let snapshot = coordinator
                .and_then(|coordinator| coordinator.catalog_entry())
                .map(|(entry, _)| entry);
            if let Some(entry) = &snapshot
                && !self.can_read_session(access, &key.owner(), entry)
            {
                return Err(missing());
            }
            if snapshot.is_none() {
                return Err(ProtocolError::new("session_busy", "Session is opening"));
            }
            return Ok(LocatedSession {
                key,
                snapshot,
                actor: Some(actor),
            });
        }
        let runtime = SessionRuntime::with_host_dir(&self.home);
        let user = access.user_id.as_str();
        let targets = match &access.owner {
            Some(owner) => vec![owner.id().to_owned()],
            None => runtime.session_targets().map_err(storage)?,
        };
        let mut found = None;
        for target in targets {
            let Some(entry) = runtime
                .read_session_entry(&target, user, session.as_str())
                .map_err(storage)?
            else {
                continue;
            };
            let owner = entry.owner.clone().unwrap_or_else(|| {
                let inferred = SessionOwner::from(&entry.summary.session_config.target);
                if inferred.id() == target {
                    inferred
                } else {
                    SessionOwner::Agent {
                        agent_id: target.clone(),
                    }
                }
            });
            if (only_agents && !matches!(owner, SessionOwner::Agent { .. }))
                || access
                    .owner
                    .as_ref()
                    .is_some_and(|selected| selected != &owner)
                || !self.can_read_session(access, &owner, &entry)
            {
                continue;
            }
            if found.is_some() {
                return Err(conflict());
            }
            found = Some(LocatedSession {
                key: Key::from_owner(&owner, &access.user_id, session),
                snapshot: Some(entry),
                actor: None,
            });
        }
        found.ok_or_else(missing)
    }

    async fn open_managed(
        self: &Arc<Self>,
        access: &SessionAccess,
        key: Key,
        create: &SessionCreateRequest,
        saved: Option<SessionCatalogEntry>,
    ) -> Result<mpsc::Sender<Command>, ProtocolError> {
        SessionRuntimeCheck::validate(&self.home, &key)?;
        let owner = key.owner();
        let (definition, model, sdk_user_matches) = match &owner {
            SessionOwner::Agent { agent_id } => {
                let source = SingleAgentSource::AgentId(agent_id.clone());
                let (config, _) = SingleAgentPlanBuilder::with_home_dir(&self.home)
                    .load_config(&source)
                    .await
                    .map_err(|e| ProtocolError::new("config_not_found", e))?;
                (
                    DefinitionTarget::Agent { source },
                    config.model.model,
                    config.agent.user_id == key.user,
                )
            }
            SessionOwner::Workflow { workflow_id } => (
                DefinitionTarget::Workflow {
                    workflow_id: workflow_id.clone(),
                    input: serde_json::Value::Null,
                },
                "workflow".into(),
                true,
            ),
            SessionOwner::PluginPlan { plan_id } => {
                let PlanTarget::PluginPlan { config, .. } = &create.target else {
                    return Err(conflict());
                };
                (
                    DefinitionTarget::PluginPlan {
                        plan_id: plan_id.clone(),
                        config: config.clone(),
                    },
                    "plugin".into(),
                    true,
                )
            }
        };
        let stored_workspace = saved
            .as_ref()
            .map(|entry| Path::new(&entry.summary.session_config.workspace.root))
            .filter(|path| !path.as_os_str().is_empty());
        let workspace = SessionWorkspace::new(&self.home, &key)?.resolve(
            create.workspace.as_deref().map(Path::new),
            stored_workspace
                .or(access.inherited_workspace.as_deref())
                .or(access.workspace.as_deref()),
        )?;
        super::super::session::management::authorize_workspace(
            &workspace,
            access.workspace.as_deref(),
        )?;
        let binding = self
            .stored_lark_binding(&key)
            .map(|stored| stored.open.binding)
            .flatten();
        let internal_channel = binding
            .is_none()
            .then(|| {
                saved
                    .as_ref()
                    .and_then(|entry| entry.internal_channel.clone())
                    .or_else(|| {
                        (access.origin == SessionOrigin::SessionTool)
                            .then(|| access.channel.clone())
                            .flatten()
                    })
            })
            .flatten();
        let open = StoredSessionSpec {
            target: definition,
            session_id: Some(key.session.clone()),
            workspace: Some(workspace),
            resume: None,
            binding,
        };
        let origin = saved
            .as_ref()
            .and_then(|entry| entry.origin)
            .unwrap_or(access.origin);
        let allow_sdk_access = sdk_user_matches && internal_channel.is_none();
        self.register_actor(
            key,
            open,
            model,
            create,
            saved.map(|entry| StoredSessionConfig::Snapshot(Box::new(entry))),
            origin,
            internal_channel,
            allow_sdk_access,
        )
    }

    fn stored_lark_binding(&self, key: &Key) -> Option<StoredLarkBinding> {
        let bytes = std::fs::read(self.lark_binding_path(key)).ok()?;
        let stored: StoredLarkBinding = serde_json::from_slice(&bytes).ok()?;
        (stored.target_id == key.target).then_some(stored)
    }

    async fn dispatch_managed(
        actor: mpsc::Sender<Command>,
        access: SessionAccess,
        request: SessionManagementRequest,
    ) -> Result<SessionManagementResponse, ProtocolError> {
        let (reply, result) = oneshot::channel();
        actor
            .send(Command::Managed {
                access,
                request,
                reply,
            })
            .await
            .map_err(|_| missing())?;
        result.await.map_err(|_| missing())?
    }

    async fn managed(
        self: &Arc<Self>,
        mut access: SessionAccess,
        request: SessionManagementRequest,
    ) -> Result<SessionManagementResponse, ProtocolError> {
        use SessionManagementRequest::*;
        // Keep offline open and first publication together. Online commands only need their Actor.
        let guard = self.management_open.lock().await;
        let (actor, already_online) = match &request {
            Create(create) | Open(create) => {
                let owner = access
                    .owner
                    .clone()
                    .unwrap_or_else(|| SessionOwner::from(&create.target));
                let session = create
                    .session_id
                    .clone()
                    .unwrap_or_else(|| SessionId::new(wd_tools::uuid::v4()).unwrap());
                match self.locate(&access, &session, false) {
                    Ok(found) => {
                        if matches!(&request, Create(_)) || found.key.owner() != owner {
                            return Err(conflict());
                        }
                        match found.actor {
                            Some(actor) => (actor, true),
                            None => (
                                self.open_managed(&access, found.key, create, found.snapshot)
                                    .await?,
                                false,
                            ),
                        }
                    }
                    Err(error) if error.code == "session_not_found" => {
                        let key = Key::from_owner(&owner, &access.user_id, &session);
                        (self.open_managed(&access, key, create, None).await?, false)
                    }
                    Err(error) => return Err(error),
                }
            }
            Run(run) => {
                if access.channel.is_some() && access.origin != SessionOrigin::SessionTool {
                    return Err(ProtocolError::new(
                        "forbidden",
                        "Lark execution requires a gateway topic binding",
                    ));
                }
                if let Some(channel) = &access.channel
                    && access
                        .delegation
                        .as_ref()
                        .and_then(|delegation| delegation.service_id.as_ref())
                        .is_none()
                {
                    let config = Config::load(&self.home)
                        .map_err(|error| ProtocolError::new("forbidden", error))?;
                    if channel.app_id != config.app_id
                        || channel.tenant_key != config.tenant_key
                        || channel.chat_id.is_empty()
                        || !matches!(channel.chat_type.as_str(), "p2p" | "group")
                        || config
                            .user_id_whitelist
                            .as_ref()
                            .is_some_and(|users| !users.contains(&access.user_id.to_string()))
                    {
                        return Err(ProtocolError::new(
                            "forbidden",
                            "Invalid delegated Lark identity",
                        ));
                    }
                }
                let preassigned = access
                    .delegation
                    .as_ref()
                    .and_then(|delegation| delegation.new_session_id.as_ref());
                let generated = if run.session_id.is_none() && preassigned.is_none() {
                    access
                        .request_id
                        .as_ref()
                        .map(|request| generated_run_session(&access.user_id, request))
                } else {
                    None
                };
                let lookup = run
                    .session_id
                    .as_ref()
                    .or(preassigned)
                    .or(generated.as_ref());
                let found = match lookup.map(|id| self.locate(&access, id, true)).transpose() {
                    Err(error)
                        if (preassigned.is_some() || generated.is_some())
                            && error.code == "session_not_found" =>
                    {
                        None
                    }
                    result => result?,
                };
                if let Some(found) = found {
                    let id = lookup.expect("existing session was located");
                    if let Some(fact) = access
                        .request_id
                        .as_ref()
                        .and_then(|id| found.snapshot.as_ref()?.run_receipts.get(id))
                    {
                        if access.run_fingerprint.as_ref() != Some(&fact.fingerprint) {
                            return Err(ProtocolError::new(
                                "request_id_conflict",
                                "Run request is already bound to another input",
                            ));
                        }
                        return Ok(SessionManagementResponse::Run(SessionRunAccepted {
                            session_id: id.clone(),
                            execution_id: fact.execution_id.clone(),
                            accepted: true,
                            steered: fact.steered,
                        }));
                    }
                    if let Some(delegation) = &access.delegation
                        && let Some(fact) = access
                            .request_id
                            .as_ref()
                            .and_then(|id| found.snapshot.as_ref()?.delegations.get(id))
                    {
                        if fact.callback_id != delegation.callback_id
                            || fact.service_id != delegation.service_id
                        {
                            return Err(conflict());
                        }
                        return Ok(SessionManagementResponse::Run(SessionRunAccepted {
                            session_id: id.clone(),
                            execution_id: fact.execution.execution_id.clone(),
                            accepted: true,
                            steered: false,
                        }));
                    }
                    if generated.is_some() || preassigned.is_some() {
                        return Err(conflict());
                    }
                    if run.steer {
                        access.expected_execution = found
                            .snapshot
                            .as_ref()
                            .and_then(|entry| entry.summary.active_execution.clone());
                        if access.expected_execution.is_none() {
                            return Err(ProtocolError::new(
                                "round_not_active",
                                "Session has no active Agent execution",
                            ));
                        }
                    }
                    if let Some(actor) = found.actor {
                        (actor, true)
                    } else {
                        if run.steer {
                            return Err(ProtocolError::new(
                                "round_not_active",
                                "Session has no active Agent execution",
                            ));
                        }
                        let create = SessionCreateRequest {
                            session_id: Some(id.clone()),
                            target: target_for(&found.key.owner()),
                            name: String::new(),
                            workspace: None,
                            options: Default::default(),
                            channels: Vec::new(),
                        };
                        (
                            self.open_managed(&access, found.key, &create, found.snapshot)
                                .await?,
                            false,
                        )
                    }
                } else {
                    let owner = access.owner.clone().ok_or_else(|| {
                        ProtocolError::new("invalid_message", "agent_id is required")
                    })?;
                    let id = preassigned
                        .or(generated.as_ref())
                        .cloned()
                        .unwrap_or_else(|| SessionId::new(wd_tools::uuid::v4()).unwrap());
                    let create = SessionCreateRequest {
                        session_id: Some(id.clone()),
                        target: target_for(&owner),
                        name: String::new(),
                        workspace: None,
                        options: Default::default(),
                        channels: Vec::new(),
                    };
                    let key = Key::from_owner(&owner, &access.user_id, &id);
                    (self.open_managed(&access, key, &create, None).await?, false)
                }
            }
            Update { session_id, .. }
            | Rename { session_id, .. }
            | Archive { session_id }
            | UpdateDesc { session_id, .. }
            | Stop { session_id, .. }
            | ExecutionGet { session_id, .. }
            | History { session_id, .. }
            | ClearHistory { session_id }
            | Clean { session_id } => {
                let found = self.locate(&access, session_id, false)?;
                if let Some(actor) = found.actor {
                    (actor, true)
                } else {
                    let target = found
                        .snapshot
                        .as_ref()
                        .map(|entry| entry.summary.session_config.target.clone())
                        .unwrap_or_else(|| target_for(&found.key.owner()));
                    let create = SessionCreateRequest {
                        session_id: Some(session_id.clone()),
                        target,
                        name: String::new(),
                        workspace: None,
                        options: Default::default(),
                        channels: Vec::new(),
                    };
                    (
                        self.open_managed(&access, found.key, &create, found.snapshot)
                            .await?,
                        false,
                    )
                }
            }
            Get(_) | List(_) => unreachable!("Runtime handles directory requests"),
        };
        if already_online {
            drop(guard);
            return Self::dispatch_managed(actor, access, request).await;
        }
        Self::dispatch_managed(actor, access, request).await
    }

    async fn manage_with_replay(
        self: &Arc<Self>,
        mut access: SessionAccess,
        request: SessionManagementRequest,
    ) -> Result<SessionManagementResponse> {
        let (SessionManagementRequest::Run(run), Some(id)) = (&request, &access.request_id) else {
            return self.managed(access, request).await;
        };
        let message = Message::request(id.clone(), None, RequestPayload::SessionRun(run.clone()))
            .map_err(|e| ProtocolError::new("invalid_message", e))?;
        let id = id.to_string();
        let body = serde_json::json!({
            "message": message,
            "channel": access.channel,
            "owner": access.owner,
            "origin": access.origin,
            "delegation_service": access.delegation.as_ref().and_then(|delegation| delegation.service_id.as_ref()),
            "callback_id": access.delegation.as_ref().map(|delegation| &delegation.callback_id),
        })
        .to_string();
        access.run_fingerprint = Some(format!("{:x}", Sha256::digest(body.as_bytes())));
        let cache = self
            .run_requests
            .lock()
            .unwrap()
            .entry(access.user_id.to_string())
            .or_insert_with(|| {
                Arc::new(tokio::sync::Mutex::new(
                    super::super::replay::Requests::new(),
                ))
            })
            .clone();
        let mut requests = cache.lock().await;
        if let Some(response) = requests.get(&id, &body)? {
            let receipt = serde_json::from_value(response.payload)
                .map_err(|e| ProtocolError::new("internal_error", e))?;
            return Ok(SessionManagementResponse::Run(receipt));
        }
        let result = self.managed(access, request).await?;
        if let SessionManagementResponse::Run(receipt) = &result {
            let response = ResponseMessage::success(
                &message,
                None,
                "OK",
                Some(ResponsePayload::SessionRun(receipt.clone())),
            )
            .map_err(|e| ProtocolError::new("internal_error", e))?;
            requests.push_for_session(id, body, response, Some(receipt.session_id.clone()));
        }
        Ok(result)
    }
}

fn generated_run_session(user: &UserId, request: &RequestId) -> SessionId {
    let mut hash = Sha256::new();
    hash.update(user.as_str());
    hash.update([0]);
    hash.update(request.as_str());
    let id = format!("{:x}", hash.finalize());
    SessionId::new(format!("run-{}", &id[..32])).expect("generated Session ID")
}

#[async_trait::async_trait]
impl SessionManagementHost for Registry {
    fn online_sessions(
        &self,
        owner: &SessionOwner,
        user: Option<&UserId>,
    ) -> Vec<SessionDirectoryEntry> {
        let coordinators = self
            .state
            .lock()
            .unwrap()
            .entries
            .values()
            .filter(|entry| {
                &entry.key.owner() == owner
                    && user.is_none_or(|user| user.as_str() == entry.key.user)
                    && !entry.closing
            })
            .filter_map(|entry| entry.coordinator.clone())
            .collect::<Vec<_>>();
        coordinators
            .into_iter()
            .filter_map(|coordinator| {
                coordinator
                    .catalog_entry()
                    .map(|(entry, active_workspace)| SessionDirectoryEntry {
                        entry,
                        online: true,
                        active_workspace,
                    })
            })
            .collect()
    }

    fn can_read_session(
        &self,
        access: &SessionAccess,
        owner: &SessionOwner,
        entry: &SessionCatalogEntry,
    ) -> bool {
        let user = &entry.summary.user_info.user_id;
        if access.legacy_lark_directory {
            return user == &access.user_id;
        }
        let session = &entry.summary.session_config.session_id;
        let key = Key::from_owner(owner, user, session);
        let stored = self.stored_lark_binding(&key);
        let binding = stored
            .as_ref()
            .and_then(|stored| stored.open.binding.as_ref());
        let has_lark_channel = entry
            .summary
            .session_config
            .channels
            .iter()
            .any(|channel| matches!(channel, ChannelBinding::Lark { .. }));
        let is_lark = entry.origin == Some(SessionOrigin::Lark)
            || has_lark_channel
            || session.as_str().starts_with("lark-v1-")
            || binding.is_some()
            || entry.internal_channel.is_some();
        match (&access.channel, binding) {
            (None, _) => !is_lark,
            (Some(scope), Some(binding)) => {
                stored
                    .as_ref()
                    .is_some_and(|stored| stored.target_id == key.target)
                    && binding.user_id == key.user
                    && binding.app_id == scope.app_id
                    && binding.tenant_key == scope.tenant_key
                    && binding.chat_id == scope.chat_id
                    && binding.chat_type == scope.chat_type
                    && identity::owns_session(binding, &key.session)
            }
            (Some(scope), None) => {
                if let Some(channel) = &entry.internal_channel {
                    return channel == scope;
                }
                is_lark
                    && identity::owns_session(
                        &LarkPrincipal {
                            session_mapping_version: 1,
                            thread_id: String::new(),
                            channel: "lark".into(),
                            user_id: key.user,
                            app_id: scope.app_id.clone(),
                            tenant_key: scope.tenant_key.clone(),
                            chat_type: scope.chat_type.clone(),
                            chat_id: scope.chat_id.clone(),
                        },
                        session.as_str(),
                    )
            }
        }
    }

    fn track_callbacks(&self, owner: &SessionOwner, key: &SessionKey) {
        self.callback_parents
            .lock()
            .unwrap()
            .insert(Key::from_owner(owner, &key.user_id, &key.session_id));
    }

    async fn manage_session(
        self: Arc<Self>,
        access: SessionAccess,
        request: SessionManagementRequest,
    ) -> Result<SessionManagementResponse, SessionManagementError> {
        self.manage_with_replay(access, request)
            .await
            .map_err(|error| SessionManagementError::new(error.code, error.message))
    }

    async fn manage_delegation(
        self: Arc<Self>,
        access: &SessionAccess,
        operation: &SessionDelegationOperation,
    ) -> Result<SessionDelegationResult, SessionManagementError> {
        self.manage_delegated_execution(access, operation, None)
            .await
            .map_err(|error| SessionManagementError::new(error.code, error.message))
    }
}
