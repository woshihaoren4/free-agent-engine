use crate::{
    lark::{config::Config, identity},
    protocol::ProtocolError,
    session_host::LarkPrincipal,
};
use fae_agent::{PlanTarget, SingleAgentPlanBuilder, SingleAgentSource, protocol::*};
use fae_engine::{SessionCatalogMatch, SessionRuntime};

use super::registry::Registry;

pub(super) async fn query(
    registry: &Registry,
    body: &RequestPayload,
    principal: Option<&LarkPrincipal>,
) -> Result<ResponsePayload, ProtocolError> {
    let invalid = |message| ProtocolError::new("invalid_message", message);
    let agent_id = match body {
        RequestPayload::SessionList(args) if (1..=SESSION_LIST_MAX).contains(&args.limit) => {
            &args.agent_id
        }
        RequestPayload::SessionState(args)
            if !args.name.trim().is_empty() && !args.name.chars().any(char::is_control) =>
        {
            &args.agent_id
        }
        RequestPayload::SessionList(_) => return Err(invalid("Session list limit must be 1–100")),
        _ => return Err(invalid("Session name or ID is required")),
    };
    let source = SingleAgentSource::AgentId(agent_id.clone());
    if let Some(principal) = principal {
        let config =
            Config::load(&registry.home).map_err(|e| ProtocolError::new("forbidden", e))?;
        identity::validate_catalog(
            &config,
            principal,
            &PlanTarget::Agent {
                agent_id: agent_id.clone(),
            },
        )
        .map_err(|e| ProtocolError::new("forbidden", e))?;
        if config
            .user_id_whitelist
            .as_ref()
            .is_some_and(|users| !users.contains(&principal.user_id))
        {
            return Err(ProtocolError::new("forbidden", "权限不足"));
        }
    }
    let (config, _) = SingleAgentPlanBuilder::with_home_dir(&registry.home)
        .load_config(&source)
        .await
        .map_err(|e| ProtocolError::new("config_not_found", e))?;
    let target = config.agent.name;
    let user = principal.map_or(config.agent.user_id, |p| p.user_id.clone());
    let catalog = {
        let (home, target, user) = (registry.home.clone(), target.clone(), user.clone());
        tokio::task::spawn_blocking(move || {
            SessionRuntime::with_host_dir(home).session_catalog(&target, &user)
        })
        .await
        .map_err(|e| ProtocolError::new("internal_error", e))?
        .map_err(|e| ProtocolError::new("storage_failed", e))?
    };
    match body {
        RequestPayload::SessionList(args) => Ok(ResponsePayload::SessionList(
            catalog
                .list(args.limit)
                .into_iter()
                .map(|entry| SessionListItem {
                    session_id: entry.summary.session_config.session_id,
                    name: entry.summary.session_config.name,
                    last_used_at: entry.last_used_at,
                })
                .collect(),
        )),
        RequestPayload::SessionState(args) => {
            let entry = match catalog.state(&args.name) {
                SessionCatalogMatch::Found(entry) => entry,
                SessionCatalogMatch::Missing => {
                    return Err(ProtocolError::new(
                        "session_not_found",
                        "Session does not exist",
                    ));
                }
                SessionCatalogMatch::Ambiguous => {
                    return Err(ProtocolError::new(
                        "session_binding_conflict",
                        "Multiple sessions have this name; use an ID from /session list",
                    ));
                }
            };
            let id = &entry.summary.session_config.session_id;
            let live = registry
                .state
                .lock()
                .unwrap()
                .entries
                .values()
                .find(|item| {
                    item.key.target == target
                        && item.key.user == user
                        && item.key.session == id.as_str()
                })
                .and_then(|item| item.handle.as_ref())
                .map(|handle| handle.read_summary());
            let online = live.is_some();
            let mut summary = live.unwrap_or(entry.summary);
            if !online {
                // A persisted snapshot cannot attest to a running execution.
                summary.active_execution = None;
            }
            summary.session_config.workspace.project_files.clear();
            Ok(ResponsePayload::SessionState(SessionStateResult {
                last_used_at: entry.last_used_at,
                online,
                legacy: entry.legacy && !online,
                summary,
            }))
        }
        _ => unreachable!(),
    }
}
