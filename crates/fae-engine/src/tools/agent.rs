use fae_agent::{
    AgentInput, AgentToolInvocation, Ctx, SessionId, SingleAgentEnv, TaskMeta, TaskReq, TaskType,
    ToolInvocation, ToolRequest, ToolResponse, Tools, to_plan_ty,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AGENT, effective_tool_name, parse_arguments, request_tool_name, unsupported_tool};

mod remote;

pub(crate) use remote::STOP_TIMEOUT as REMOTE_AGENT_STOP_TIMEOUT;

#[derive(Debug, Default)]
pub struct AgentTool;

#[derive(Debug, Deserialize)]
struct AgentArgs {
    agent_id: String,
    input: String,
    session_id: Option<String>,
}

#[async_trait::async_trait]
impl Tools for AgentTool {
    fn toolsets(&self) -> Vec<&str> {
        vec![AGENT]
    }

    async fn desc(&self, _ctx: &Ctx, tool_name: &str) -> anyhow::Result<Value> {
        if effective_tool_name(tool_name) != AGENT {
            return Err(unsupported_tool(tool_name));
        }

        Ok(json!({
            "name": AGENT,
            "description": "Run a configured single agent and return its final output.",
            "parameters": {
                "type": "object",
                "properties": {
                    "agent_id": {
                        "type": "string",
                        "description": "Agent ID loaded from FAE_HOST/agents."
                    },
                    "input": {
                        "type": "string",
                        "description": "The complete task and context for the agent."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID override."
                    }
                },
                "required": ["agent_id", "input"],
                "additionalProperties": false
            }
        }))
    }

    async fn exec(&self, ctx: &Ctx, mut req: ToolRequest) -> anyhow::Result<ToolResponse> {
        if request_tool_name(&req) != AGENT {
            return Err(unsupported_tool(req.get_tool_name()));
        }

        let args: AgentArgs = match parse_arguments(req.get_arguments()) {
            Ok(args) => args,
            Err(resp) => return Ok(resp),
        };
        if args.agent_id.trim().is_empty() {
            return Ok(ToolResponse::with_error(
                400,
                "agent_id cannot be empty".to_string(),
            ));
        }
        if args.input.trim().is_empty() {
            return Ok(ToolResponse::with_error(
                400,
                "input cannot be empty".to_string(),
            ));
        }

        let invocation = req.take_invocation();
        if let Some(ToolInvocation::Agent(invocation)) = &invocation
            && let Some(target) = invocation.cloud_target(&args.agent_id)?
        {
            let scope = ctx.scope()?;
            let session_id = scope
                .execution
                .as_ref()
                .map(|binding| binding.session.key().session_id)
                .or_else(|| {
                    scope.session.as_ref().and_then(|session| {
                        fae_agent::SessionId::new(session.session_id.clone()).ok()
                    })
                });
            let Some(session_id) = session_id else {
                return Ok(ToolResponse::with_error(
                    400,
                    "cloud sub-agent requires a caller session ID".into(),
                ));
            };
            if args
                .session_id
                .as_deref()
                .is_some_and(|id| id != session_id.as_str())
            {
                return Ok(ToolResponse::with_error(
                    400,
                    "cloud sub-agent cannot override its execution session".into(),
                ));
            }
            return match remote::call(
                ctx,
                target,
                session_id,
                &args.agent_id,
                AgentInput::text(args.input).portable_content().await?,
            )
            .await
            {
                Ok(output) => result(output),
                Err(error) => Ok(ToolResponse::with_error(
                    error
                        .downcast_ref::<crate::session::transport::ResponseError>()
                        .map_or(500, |e| e.code as u16 as i32),
                    format!("cloud sub-agent `{}`: {error:#}", args.agent_id),
                )),
            };
        }

        let (mut env, session) = match invocation {
            Some(ToolInvocation::Agent(invocation)) => {
                invocation.into_env(ctx, &args.agent_id, args.input)?
            }
            Some(ToolInvocation::Session(_)) => unreachable!("Session dispatch uses SessionTool"),
            None => {
                let scope = ctx.scope()?;
                if let Some(parent) = &scope.session {
                    SingleAgentEnv::new_with_parent_agent(
                        fae_agent::SingleAgentSource::AgentId(args.agent_id),
                        args.input,
                        parent.session.clone(),
                        scope
                            .agent_id
                            .clone()
                            .or(scope.workflow_id.clone())
                            .unwrap_or_else(|| "caller".into()),
                    )
                } else {
                    SingleAgentEnv::from_agent_id_with_user_id(
                        args.agent_id,
                        args.input,
                        &scope.user.user_id,
                    )
                }
            }
        };
        if let Some(session_id) = args.session_id {
            if let Some(binding) = ctx.scope()?.execution.as_ref() {
                anyhow::ensure!(
                    binding.session.key().session_id.as_str() == session_id,
                    "child Agent cannot override its execution session"
                );
            }
            env = env.with_session_id(session_id);
        }
        if let Some(binding) = ctx.scope()?.execution.as_ref() {
            env = env.with_session_id(binding.session.key().session_id.to_string());
        }

        execute(ctx, env, session).await
    }
}

pub(super) async fn delegate(
    ctx: &Ctx,
    invocation: AgentToolInvocation,
    agent_id: &str,
    input: AgentInput,
    session_override: Option<&SessionId>,
) -> anyhow::Result<ToolResponse> {
    if let Some(target) = invocation.cloud_target(agent_id)? {
        let scope = ctx.scope()?;
        let session_id = scope
            .execution
            .as_ref()
            .map(|binding| binding.session.key().session_id)
            .or_else(|| {
                scope
                    .session
                    .as_ref()
                    .and_then(|session| fae_agent::SessionId::new(session.session_id.clone()).ok())
            })
            .ok_or_else(|| anyhow::anyhow!("cloud sub-agent requires a caller session ID"))?;
        return result(
            remote::call(
                ctx,
                target,
                session_id,
                agent_id,
                input.portable_content().await?,
            )
            .await?,
        );
    }
    let (mut env, session) = invocation.into_env(ctx, agent_id, input.text)?;
    if let Some(session_id) = session_override {
        env = env.with_session_id(session_id.to_string());
    }
    execute(
        ctx,
        env.with_images(input.images.unwrap_or_default()),
        session,
    )
    .await
}

async fn execute(
    ctx: &Ctx,
    env: SingleAgentEnv,
    session: fae_agent::CommonSession,
) -> anyhow::Result<ToolResponse> {
    let engine = ctx.get_engine();
    let (child_ctx, plan) = engine
        .fork_call(ctx, to_plan_ty::<SingleAgentEnv>(), Box::new(env))
        .await?;
    engine
        .rt()
        .exec::<_, ()>(TaskReq {
            ctx: child_ctx.clone(),
            meta: TaskMeta {
                ty: TaskType::Plan,
                ..Default::default()
            },
            req: plan,
        })
        .await?;

    result(session.result().await?)
}

pub(super) fn result(output: Value) -> anyhow::Result<ToolResponse> {
    let output = match output {
        Value::String(output) => output,
        output => serde_json::to_string(&output)?,
    };
    Ok(ToolResponse::with_result(output))
}
