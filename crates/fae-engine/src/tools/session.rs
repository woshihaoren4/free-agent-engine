use std::{sync::Arc, time::Duration};

use fae_agent::{protocol::*, *};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AGENT, ok_json, request_tool_name, unsupported_tool};
use crate::{
    SessionAccess, SessionDelegationAccess, SessionRuntime,
    session::{
        delegation::{self, DelegationClient},
        transport::outcome_result,
    },
};

#[derive(Debug, Default)]
pub(super) struct SessionTool {
    pub(super) runtime: Option<Arc<SessionRuntime>>,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Get {
        session_id: Option<SessionId>,
        user_id: Option<UserId>,
        callback_id: Option<RequestId>,
    },
    List {
        user_id: Option<UserId>,
        status: Option<SessionStatus>,
        time: Option<SessionTimeRange>,
        regex: Option<String>,
        limit: Option<usize>,
        cursor: Option<String>,
    },
    Run(SessionRunRequest),
    Update {
        session_id: Option<SessionId>,
        name: Option<String>,
        #[serde(default, deserialize_with = "present_desc")]
        desc: Option<Option<String>>,
        #[serde(default)]
        archive: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRun {
    agent_id: String,
    input: String,
    session_id: Option<SessionId>,
}

fn operation(req: &ToolRequest) -> serde_json::Result<Operation> {
    if request_tool_name(req) != AGENT {
        return serde_json::from_str(req.get_arguments());
    }
    let call: LegacyRun = serde_json::from_str(req.get_arguments())?;
    Ok(Operation::Run(SessionRunRequest {
        agent_id: Some(call.agent_id),
        input: vec![ContentBlock::Text { text: call.input }],
        session_id: call.session_id,
        steer: false,
        name: None,
        desc: None,
        workspace: None,
    }))
}

fn present_desc<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> std::result::Result<Option<Option<String>>, D::Error> {
    Option::deserialize(de).map(Some)
}

type OperationResult<T> = std::result::Result<T, SessionManagementError>;

fn forbidden(message: &str) -> SessionManagementError {
    SessionManagementError::new("forbidden", message)
}

fn invalid(message: impl std::fmt::Display) -> SessionManagementError {
    SessionManagementError::new("invalid_message", message)
}

fn caller_plan(binding: &ExecutionBinding) -> Option<InvocationView> {
    let execution = binding
        .session
        .execution(Some(&binding.execution_id))
        .ok()?;
    let mut current = &binding.invocation_id;
    loop {
        let invocation = execution
            .invocations
            .iter()
            .find(|item| &item.invocation_id == current)?;
        if invocation.kind == InvocationKind::Plan {
            return Some(invocation.clone());
        }
        current = invocation.parent_invocation_id.as_ref()?;
    }
}

#[async_trait::async_trait]
impl Tools for SessionTool {
    fn toolsets(&self) -> Vec<&str> {
        vec![SESSION_TOOL_NAME]
    }

    async fn desc(&self, _ctx: &Ctx, tool_name: &str) -> anyhow::Result<Value> {
        if super::effective_tool_name(tool_name) != SESSION_TOOL_NAME {
            return Err(unsupported_tool(tool_name));
        }
        Ok(session_tool_definition(&[], true))
    }

    async fn exec(&self, ctx: &Ctx, mut req: ToolRequest) -> anyhow::Result<ToolResponse> {
        let legacy = request_tool_name(&req) == AGENT;
        let parsed = operation(&req).map_err(invalid);
        let Some(ToolInvocation::Session(invocation)) = req.take_invocation() else {
            return ok_json(
                json!({"error": {"code": "forbidden", "message": "Session tools require an Agent invocation"}}),
            );
        };
        let result = match parsed {
            Ok(operation) => self.dispatch(ctx, invocation, operation, legacy).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(response) => Ok(response),
            Err(error) => ok_json(json!({"error": {"code": error.code, "message": error.message}})),
        }
    }
}

impl SessionTool {
    fn runtime(&self) -> OperationResult<&SessionRuntime> {
        self.runtime.as_deref().ok_or_else(|| {
            SessionManagementError::new(
                "session_management_unavailable",
                "Session Runtime has no service host",
            )
        })
    }

    async fn dispatch(
        &self,
        ctx: &Ctx,
        invocation: SessionToolInvocation,
        operation: Operation,
        legacy: bool,
    ) -> OperationResult<ToolResponse> {
        let scope = ctx.scope().map_err(invalid)?;
        let binding = scope.execution.as_ref();
        let caller = binding.and_then(caller_plan);
        let current_session = binding.map(|binding| binding.session.key().session_id);
        let grant = scope.session_tools.as_deref();
        let can_manage = grant.is_some_and(|grant| {
            grant.owner
                == (SessionOwner::Agent {
                    agent_id: invocation.caller_agent_id.clone(),
                })
        }) && caller
            .as_ref()
            .is_some_and(|caller| caller.parent_invocation_id.is_none())
            && scope.workflow_id.is_none()
            && scope.node_id.is_none()
            && scope.agent_id.as_deref() == Some(invocation.caller_agent_id.as_str());
        if let Operation::Get {
            callback_id: Some(_),
            session_id,
            user_id,
        } = &operation
        {
            if session_id.is_some() || user_id.is_some() {
                return Err(invalid("callback_id is used without session_id or user_id"));
            }
        }
        if let Operation::Run(run) = &operation {
            let same_session = run.session_id.as_ref().is_none_or(|id| {
                current_session.as_ref() == Some(id)
                    || scope
                        .session
                        .as_ref()
                        .is_some_and(|session| session.session_id == id.as_str())
            });
            let legacy_override = legacy && binding.is_none() && !same_session;
            if invocation.mode == SubAgentMode::Sync
                && !run.steer
                && run.name.is_none()
                && run.desc.is_none()
                && run.workspace.is_none()
                && let (Some(delegate), Some(agent_id)) = (&invocation.delegate, &run.agent_id)
                && (same_session || legacy_override && !delegate.is_cloud())
            {
                if invocation.ancestors.contains(agent_id) {
                    return Err(forbidden("Agent cannot delegate to an ancestor"));
                }
                let input = AgentInput::from_content(
                    &run.input,
                    grant.map(|g| g.workspace_grant.as_path()),
                )
                .await?;
                let result = super::agent::delegate(
                    ctx,
                    delegate.clone(),
                    agent_id,
                    input,
                    run.session_id.as_ref().filter(|_| legacy_override),
                )
                .await;
                return match result {
                    Err(error) if legacy && delegate.is_cloud() => Ok(ToolResponse::with_error(
                        error
                            .downcast_ref::<crate::session::transport::ResponseError>()
                            .map_or(500, |error| error.code as u16 as i32),
                        format!("cloud sub-agent `{agent_id}`: {error:#}"),
                    )),
                    result => result
                        .map_err(|error| SessionManagementError::new("delegation_failed", error)),
                };
            }
        }
        let grant = grant.ok_or_else(|| forbidden("No authorized session binding"))?;
        let binding = binding.ok_or_else(|| forbidden("No active execution binding"))?;
        let caller = caller.ok_or_else(|| forbidden("No calling Plan invocation"))?;
        let current_session = current_session.expect("execution has a session");
        let request_id = RequestId::new(format!("{}-{}", caller.invocation_id, invocation.call_id))
            .map_err(invalid)?;
        let mut access = SessionAccess {
            user_id: binding.session.key().user_id,
            metadata_admin: grant.metadata_admin && can_manage,
            origin: grant.origin,
            channel: grant.channel.clone(),
            legacy_lark_directory: false,
            workspace: Some(grant.workspace_grant.clone()),
            inherited_workspace: scope.workspace.clone(),
            owner: Some(grant.owner.clone()),
            request_id: Some(request_id),
            run_fingerprint: None,
            expected_execution: None,
            ancestor_agents: invocation.ancestors.clone(),
            delegation: None,
        };
        let request = match operation {
            Operation::Get {
                callback_id: Some(id),
                ..
            } => {
                let record = binding
                    .session
                    .callback(&id, &invocation.caller_agent_id)
                    .filter(|record| record.channel == grant.channel)
                    .ok_or_else(|| {
                        SessionManagementError::new("callback_not_found", "Callback does not exist")
                    })?;
                return ok_json(json!({
                    "callback": record.result,
                    "accepted": record.result.execution_id.is_some(),
                    "processed": record.processed,
                }))
                .map_err(invalid);
            }
            Operation::Get {
                session_id,
                user_id,
                ..
            } if can_manage => {
                if session_id.is_none()
                    && user_id.as_ref().is_some_and(|user| user != &access.user_id)
                {
                    return Err(invalid("Cross-user lookup requires session_id"));
                }
                let user_id = if session_id.is_none() {
                    Some(access.user_id.clone())
                } else {
                    user_id
                };
                SessionManagementRequest::Get(SessionGetRequest {
                    owner: grant.owner.clone(),
                    user_id,
                    session_id: session_id.or(Some(current_session)),
                    name: None,
                })
            }
            Operation::List {
                user_id,
                status,
                time,
                regex,
                limit,
                cursor,
            } if can_manage => SessionManagementRequest::List(SessionCatalogRequest {
                owner: grant.owner.clone(),
                user_id,
                status,
                time,
                regex,
                limit,
                cursor,
            }),
            Operation::Update {
                session_id,
                name,
                desc,
                archive,
            } if can_manage => {
                access.metadata_admin = false;
                SessionManagementRequest::Update {
                    session_id: session_id.unwrap_or(current_session),
                    metadata: SessionMetadataUpdate {
                        name,
                        desc,
                        archive,
                    },
                    defaults: ConfigUpdateRequest::default(),
                }
            }
            Operation::Run(run) => return self.run(ctx, access, invocation, can_manage, run).await,
            _ => {
                return Err(forbidden(
                    "This Agent cannot access the parent session directory",
                ));
            }
        };
        match self.runtime()?.manage(access, request).await? {
            SessionManagementResponse::Metadata(metadata) => ok_json(metadata).map_err(invalid),
            SessionManagementResponse::Catalog(page) => ok_json(page).map_err(invalid),
            _ => Err(SessionManagementError::new(
                "internal_error",
                "Unexpected Session Runtime response",
            )),
        }
    }

    async fn run(
        &self,
        ctx: &Ctx,
        mut access: SessionAccess,
        invocation: SessionToolInvocation,
        can_manage: bool,
        mut run: SessionRunRequest,
    ) -> OperationResult<ToolResponse> {
        let agent_id = run
            .agent_id
            .as_deref()
            .unwrap_or(&invocation.caller_agent_id);
        if invocation.delegate.is_none() && (!can_manage || agent_id != invocation.caller_agent_id)
        {
            return Err(SessionManagementError::new(
                "session_not_found",
                "Session or Agent is outside the caller's authorization",
            ));
        }
        if invocation.delegate.is_some() && invocation.ancestors.iter().any(|id| id == agent_id) {
            return Err(forbidden("Agent cannot delegate to an ancestor"));
        }
        if !run.steer
            && ctx
                .scope()
                .map_err(invalid)?
                .execution_origin
                .as_deref()
                .is_some_and(|origin| matches!(origin, "session.run" | "session_callback"))
        {
            return Err(forbidden(
                "Derived executions cannot start independent executions",
            ));
        }
        if access.channel.is_some() && invocation.delegate.is_none() {
            return Err(forbidden("Lark conversations must run through the gateway"));
        }
        let remote = if let Some(target) = invocation
            .delegate
            .as_ref()
            .map(|delegate| delegate.cloud_target(agent_id))
            .transpose()
            .map_err(invalid)?
            .flatten()
        {
            let credentials = target.delegation.clone().ok_or_else(|| {
                SessionManagementError::new(
                    "remote_delegation_unavailable",
                    "Independent remote runs require a delegation service credential",
                )
            })?;
            let client = DelegationClient::new(
                &target.addr,
                credentials,
                SessionDelegationScope {
                    agent_id: agent_id.to_owned(),
                    user_id: access.user_id.clone(),
                    channel: access.channel.clone(),
                },
            )?;
            let input = AgentInput::from_content(&run.input, access.workspace.as_deref()).await?;
            run.input = input.portable_content().await.map_err(invalid)?;
            if run.workspace.is_none() {
                run.workspace.clone_from(&target.workspace);
            }
            Some(client)
        } else {
            None
        };
        access.owner = Some(SessionOwner::Agent {
            agent_id: agent_id.to_owned(),
        });
        access.metadata_admin = false;
        access.origin = SessionOrigin::SessionTool;
        let runtime = self.runtime()?;
        if invocation.mode == SubAgentMode::Async && !run.steer {
            return self
                .run_async(ctx, runtime, access, invocation, run, remote)
                .await;
        }
        if let Some(remote) = remote {
            let request = access.request_id.expect("tool request ID");
            let key = SessionDelegationKey {
                session_id: run
                    .session_id
                    .clone()
                    .unwrap_or_else(|| SessionId::new(wd_tools::uuid::v4()).unwrap()),
                callback_id: request.clone(),
                input_request_id: request,
            };
            let receipt = remote.run(key.clone(), run, access.ancestor_agents).await?;
            if receipt.steered {
                return ok_json(receipt).map_err(invalid);
            }
            return wait_for_remote_result(ctx, remote, key, receipt.execution_id).await;
        }
        if !run.steer {
            access.delegation = Some(SessionDelegationAccess {
                callback_id: access.request_id.clone().expect("tool request ID"),
                new_session_id: None,
                service_id: None,
            });
        }
        let receipt = runtime.run(access.clone(), run).await?;
        if receipt.steered {
            return ok_json(receipt).map_err(invalid);
        }
        wait_for_result(ctx, runtime, access, receipt).await
    }

    async fn run_async(
        &self,
        ctx: &Ctx,
        runtime: &SessionRuntime,
        mut access: SessionAccess,
        invocation: SessionToolInvocation,
        run: SessionRunRequest,
        remote: Option<DelegationClient>,
    ) -> OperationResult<ToolResponse> {
        let scope = ctx.scope().map_err(invalid)?;
        let binding = scope
            .execution
            .as_ref()
            .ok_or_else(|| forbidden("No active execution binding"))?;
        let grant = scope
            .session_tools
            .as_ref()
            .ok_or_else(|| forbidden("No authorized session binding"))?;
        let workspace = scope
            .workspace
            .as_ref()
            .ok_or_else(|| forbidden("No execution workspace"))?;
        let caller = caller_plan(binding).ok_or_else(|| forbidden("No calling Plan invocation"))?;
        let callback_id = access.request_id.clone().expect("tool request ID");
        let agent_id = access
            .owner
            .as_ref()
            .expect("delegation target")
            .id()
            .to_owned();
        let session_id = run
            .session_id
            .clone()
            .unwrap_or_else(|| SessionId::new(wd_tools::uuid::v4()).unwrap());
        let input_excerpt = run
            .input
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .flat_map(str::chars)
            .take(240)
            .collect();
        let record = binding
            .session
            .register_callback(SessionCallbackRecord {
                result: SessionCallback {
                    callback_id: callback_id.clone(),
                    tool_call_id: invocation.call_id,
                    origin_execution_id: binding.execution_id.clone(),
                    agent_id,
                    session_id,
                    execution_id: None,
                    input_excerpt,
                    outcome: None,
                    error: None,
                },
                caller_agent_id: invocation.caller_agent_id,
                origin_invocation_id: caller.invocation_id,
                input_request_id: callback_id.clone(),
                root: caller.parent_invocation_id.is_none() && scope.workflow_id.is_none(),
                workspace: workspace.to_string_lossy().into_owned(),
                workspace_grant: grant.workspace_grant.to_string_lossy().into_owned(),
                channel: grant.channel.clone(),
                registered_at: Timestamp::now(),
                origin_succeeded: false,
                origin_stopped: false,
                processed: false,
                cleared: false,
                acknowledged: false,
                history_committed: false,
                remote: remote.as_ref().map(|client| client.identity().clone()),
                automatic_resume_attempt: None,
            })
            .map_err(|error| SessionManagementError::new("storage_failed", error))?;
        runtime.track_callbacks(&grant.owner, &binding.session.key())?;
        let key = record.delegation_key();
        let session_id = key.session_id.clone();
        access.delegation = Some(SessionDelegationAccess {
            callback_id: callback_id.clone(),
            new_session_id: run.session_id.is_none().then_some(session_id),
            service_id: None,
        });
        let receipt = match record.result.execution_id {
            Some(execution_id) => SessionRunAccepted {
                execution_id,
                session_id: record.result.session_id.clone(),
                accepted: true,
                steered: false,
            },
            None => match if let Some(remote) = remote {
                remote.run(key, run, access.ancestor_agents).await
            } else {
                runtime.run(access, run).await
            } {
                Ok(receipt) => receipt,
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "run_acceptance_unknown" | "storage_failed" | "internal_error"
                    ) =>
                {
                    return ok_json(json!({
                        "callback_id": callback_id,
                        "error": {"code": "run_acceptance_unknown", "message": error.message},
                    }))
                    .map_err(invalid);
                }
                Err(error) => {
                    binding
                        .session
                        .reject_callback(&callback_id)
                        .map_err(|cause| SessionManagementError::new("storage_failed", cause))?;
                    return Err(error);
                }
            },
        };
        if let Err(error) = binding
            .session
            .confirm_callback(&callback_id, &receipt.execution_id)
        {
            return ok_json(json!({
                "callback_id": callback_id,
                "error": {"code": "run_acceptance_unknown", "message": error.to_string()},
            }))
            .map_err(invalid);
        }
        ok_json(json!({
            "status": "started",
            "accepted": true,
            "steered": false,
            "agent_id": record.result.agent_id,
            "session_id": receipt.session_id,
            "execution_id": receipt.execution_id,
            "callback_id": callback_id,
        }))
        .map_err(invalid)
    }
}

async fn wait_for_remote_result(
    ctx: &Ctx,
    client: DelegationClient,
    key: SessionDelegationKey,
    execution_id: ExecutionId,
) -> OperationResult<ToolResponse> {
    let wait = async {
        loop {
            if let Ok((Some(view), usage)) = client.get(key.clone()).await
                && view.execution_id == execution_id
                && view.status.is_terminal()
                && let Some(outcome) = view.outcome
            {
                if let Some(binding) = ctx.scope().ok().and_then(|scope| scope.execution.clone()) {
                    binding.usage.merge_remote(
                        (
                            client.identity().endpoint.clone(),
                            key.session_id.clone(),
                            execution_id.clone(),
                        ),
                        usage,
                    );
                }
                let _ = client
                    .finish(key.clone(), execution_id.clone(), false)
                    .await;
                return outcome_result(outcome)
                    .and_then(super::agent::result)
                    .map_err(|error| SessionManagementError::new("delegation_failed", error));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    let reason = tokio::select! {
        biased;
        reason = ctx.cancellation() => reason.to_string(),
        outcome = tokio::time::timeout(delegation::EXECUTION_TIMEOUT, wait) => match outcome {
            Ok(result) => return result,
            Err(_) => "Timed out waiting for remote execution".into(),
        },
    };
    if let Some(binding) = ctx.scope().ok().and_then(|scope| scope.execution.clone()) {
        binding.usage.missing();
    }
    if !matches!(
        tokio::time::timeout(
            delegation::STOP_TIMEOUT,
            client.finish(key, execution_id, true)
        )
        .await,
        Ok(Ok(()))
    ) {
        return Err(SessionManagementError::new(
            "remote_execution_unconfirmed",
            reason,
        ));
    }
    Err(SessionManagementError::new("cancelled", reason))
}

async fn wait_for_result(
    ctx: &Ctx,
    runtime: &SessionRuntime,
    access: SessionAccess,
    receipt: SessionRunAccepted,
) -> OperationResult<ToolResponse> {
    let request_id = access.request_id.clone().expect("tool request ID");
    let key = SessionDelegationKey {
        session_id: receipt.session_id,
        callback_id: request_id.clone(),
        input_request_id: request_id,
    };
    let get = SessionDelegationOperation::Get { key: key.clone() };
    loop {
        let response = tokio::select! {
            biased;
            reason = ctx.cancellation() => {
                runtime.manage_delegation(&access, &SessionDelegationOperation::Stop {
                    key,
                    execution_id: receipt.execution_id,
                }).await?;
                return Err(SessionManagementError::new("cancelled", reason));
            }
            response = runtime.manage_delegation(&access, &get) => response,
        };
        let view = match response {
            Ok(SessionDelegationResult::Execution {
                view: Some(view), ..
            }) if view.execution_id == receipt.execution_id => Some(view),
            Err(error) if matches!(error.code.as_str(), "session_busy" | "storage_failed") => None,
            Err(error) => return Err(error),
            _ => {
                return Err(SessionManagementError::new(
                    "execution_not_found",
                    "Delegated execution is no longer available",
                ));
            }
        };
        if let Some(view) = view
            && view.status.is_terminal()
            && let Some(outcome) = view.outcome
        {
            let _ = runtime
                .manage_delegation(
                    &access,
                    &SessionDelegationOperation::Acknowledge {
                        key,
                        execution_id: receipt.execution_id,
                    },
                )
                .await;
            return outcome_result(outcome)
                .and_then(super::agent::result)
                .map_err(|error| SessionManagementError::new("delegation_failed", error));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
