use super::*;
use std::collections::HashMap;

#[derive(Default, serde::Deserialize)]
#[serde(transparent)]
pub(in crate::server) struct DelegationServices(HashMap<String, DelegationGrant>);

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegationGrant {
    token: String,
    agents: HashMap<String, PathBuf>,
    #[serde(default)]
    lark_apps: HashMap<String, String>,
}

impl DelegationServices {
    pub(super) fn validate(&self) -> anyhow::Result<()> {
        for (service, grant) in &self.0 {
            fae_agent::plugin::validate_definition_id(service)?;
            anyhow::ensure!(
                !grant.token.is_empty() && grant.token.bytes().all(|byte| byte.is_ascii_graphic()),
                "A session delegation service requires a visible ASCII token"
            );
            for (agent, workspace) in &grant.agents {
                fae_agent::plugin::validate_definition_id(agent)?;
                anyhow::ensure!(
                    workspace.is_absolute(),
                    "Delegation workspace must be absolute"
                );
            }
        }
        Ok(())
    }

    pub(in crate::server) fn authenticate(&self, service: &str, token: &[u8]) -> bool {
        self.0
            .get(service)
            .is_some_and(|grant| grant.token.as_bytes() == token)
    }

    fn authorize(&self, service: &str, scope: &SessionDelegationScope) -> Result<PathBuf> {
        let grant = self
            .0
            .get(service)
            .ok_or_else(|| ProtocolError::new("forbidden", "Unknown delegation service"))?;
        let workspace = grant.agents.get(&scope.agent_id).ok_or_else(|| {
            ProtocolError::new("forbidden", "Delegation target is not authorized")
        })?;
        if let Some(channel) = &scope.channel
            && (grant.lark_apps.get(&channel.app_id) != Some(&channel.tenant_key)
                || channel.chat_id.is_empty()
                || !matches!(channel.chat_type.as_str(), "p2p" | "group"))
        {
            return Err(ProtocolError::new(
                "forbidden",
                "Delegation channel is not authorized",
            ));
        }
        Ok(workspace.clone())
    }
}

impl Registry {
    pub(in crate::server) async fn delegate_session(
        self: &Arc<Self>,
        service: &str,
        request: &SessionDelegationRequest,
    ) -> Result<SessionDelegationResult> {
        use SessionDelegationOperation::*;
        let scope = &request.scope;
        let workspace = self.delegation_services.authorize(service, scope)?;
        let owner = SessionOwner::Agent {
            agent_id: scope.agent_id.clone(),
        };
        let mut access = SessionAccess {
            user_id: scope.user_id.clone(),
            metadata_admin: false,
            origin: SessionOrigin::SessionTool,
            channel: scope.channel.clone(),
            legacy_lark_directory: false,
            workspace: Some(workspace),
            inherited_workspace: None,
            owner: Some(owner.clone()),
            request_id: None,
            run_fingerprint: None,
            expected_execution: None,
            ancestor_agents: Vec::new(),
            delegation: None,
        };
        if let Run {
            key,
            run,
            ancestors,
        } = &request.operation
        {
            if run
                .session_id
                .as_ref()
                .is_some_and(|session| session != &key.session_id)
                || run
                    .agent_id
                    .as_ref()
                    .is_some_and(|agent| agent != &scope.agent_id)
                || ancestors.len() > 32
                || ancestors.contains(&scope.agent_id)
                || ancestors
                    .iter()
                    .any(|agent| fae_agent::plugin::validate_definition_id(agent).is_err())
            {
                return Err(ProtocolError::new(
                    "forbidden",
                    "Invalid delegated execution scope",
                ));
            }
            if run.input.iter().any(|block| matches!(block, ContentBlock::Resource { resource }
                    if !["http://", "https://", "data:"].iter().any(|scheme| resource.uri.starts_with(scheme))))
                {
                    return Err(ProtocolError::new("invalid_message", "Delegated images must use data or HTTP URLs"));
                }
            access.ancestor_agents.clone_from(ancestors);
            access.request_id = Some(key.input_request_id.clone());
            access.delegation = Some(fae_engine::SessionDelegationAccess {
                callback_id: key.callback_id.clone(),
                new_session_id: run.session_id.is_none().then(|| key.session_id.clone()),
                service_id: Some(service.into()),
            });
            let receipt = self
                .session_runtime()
                .run(access, run.clone())
                .await
                .map_err(|error| ProtocolError::new(&error.code, error.message))?;
            return Ok(SessionDelegationResult::Accepted { receipt });
        }
        self.manage_delegated_execution(&access, &request.operation, Some(service))
            .await
    }

    pub(super) async fn manage_delegated_execution(
        self: &Arc<Self>,
        access: &SessionAccess,
        operation: &SessionDelegationOperation,
        service: Option<&str>,
    ) -> Result<SessionDelegationResult> {
        use SessionDelegationOperation::*;
        let (key, execution_id, acknowledge) = match operation {
            Get { key } => (key, None, false),
            Stop { key, execution_id } => (key, Some(execution_id), false),
            Acknowledge { key, execution_id } => (key, Some(execution_id), true),
            Run { .. } => {
                return Err(ProtocolError::new(
                    "invalid_message",
                    "Delegated admission uses Session Runtime run",
                ));
            }
        };
        let located = match self.locate(access, &key.session_id, true) {
            Ok(located) => located,
            Err(error) if error.code == "session_not_found" && execution_id.is_none() => {
                return Ok(SessionDelegationResult::Execution {
                    view: None,
                    usage: None,
                });
            }
            Err(error) => return Err(error),
        };
        let Some(snapshot) = self.callback_snapshot(&located.key)? else {
            return Err(missing());
        };
        let found = snapshot
            .delegations
            .get(&key.input_request_id)
            .filter(|fact| {
                fact.callback_id == key.callback_id && fact.service_id.as_deref() == service
            });
        if let Some(id) = execution_id {
            let Some(found) = found else {
                return Err(missing());
            };
            if id != &found.execution.execution_id {
                return Err(missing());
            }
            if acknowledge {
                let (child, _) = self
                    .callback_actor(&located.key, access.channel.clone())
                    .await?;
                child
                    .acknowledge_delegation(&key.input_request_id, &key.callback_id, id)
                    .map_err(storage)?;
            } else if !found.execution.status.is_terminal()
                && let Some((child, _)) = self.live_callback_session(&located.key)?
            {
                child
                    .handle()
                    .stop(id, "Delegating execution stopped".into())
                    .map_err(storage)?;
            }
            Ok(SessionDelegationResult::Done)
        } else {
            let found = found.filter(|fact| !fact.acknowledged);
            Ok(SessionDelegationResult::Execution {
                view: found.map(|fact| Box::new(fact.execution.clone())),
                usage: found.and_then(|fact| fact.usage),
            })
        }
    }
}
