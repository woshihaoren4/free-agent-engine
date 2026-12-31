use crate::{protocol::ProtocolError, session_host::LarkPrincipal};
use fae_agent::{
    SessionManagementError, SessionManagementRequest, SessionManagementResponse, SessionOrigin,
    SessionOwner, protocol::*,
};
use std::sync::Arc;

use super::registry::Registry;

pub(super) async fn query(
    registry: &Arc<Registry>,
    request: &Message,
    body: &RequestPayload,
    principal: Option<&LarkPrincipal>,
    origin: SessionOrigin,
) -> Result<ResponsePayload, ProtocolError> {
    let runtime = registry.session_runtime();
    let (owner, legacy) = match body {
        RequestPayload::SessionInspect(args) => (args.owner.clone(), false),
        RequestPayload::SessionCatalogList(args) => (args.owner.clone(), false),
        RequestPayload::SessionRun(args) => {
            if args
                .agent_id
                .as_ref()
                .is_some_and(|id| id.trim().is_empty())
            {
                return Err(invalid("agent_id must be nonempty"));
            }
            let access = registry
                .external_run_access(args, principal, origin, request.request_id.clone().unwrap())
                .await?;
            return runtime
                .run(access, args.clone())
                .await
                .map(ResponsePayload::SessionRun)
                .map_err(management_error);
        }
        RequestPayload::SessionList(args) if (1..=SESSION_LIST_MAX).contains(&args.limit) => (
            SessionOwner::Agent {
                agent_id: args.agent_id.clone(),
            },
            true,
        ),
        RequestPayload::SessionState(args)
            if !args.name.trim().is_empty() && !args.name.chars().any(char::is_control) =>
        {
            (
                SessionOwner::Agent {
                    agent_id: args.agent_id.clone(),
                },
                true,
            )
        }
        RequestPayload::SessionList(_) => return Err(invalid("Session list limit must be 1–100")),
        _ => return Err(invalid("Session name or ID is required")),
    };
    let access = registry
        .access_for_owner(owner, principal, origin, legacy)
        .await?;
    let owner = access.owner.clone().expect("catalog target");
    match body {
        RequestPayload::SessionInspect(args) => {
            let args = fae_agent::SessionGetRequest {
                owner,
                ..args.clone()
            };
            let response = runtime
                .manage(access, SessionManagementRequest::Get(args))
                .await
                .map_err(management_error)?;
            let SessionManagementResponse::Metadata(metadata) = response else {
                unreachable!()
            };
            Ok(ResponsePayload::SessionInspect(*metadata))
        }
        RequestPayload::SessionCatalogList(args) => {
            let args = fae_agent::SessionCatalogRequest {
                owner,
                ..args.clone()
            };
            let response = runtime
                .manage(access, SessionManagementRequest::List(args))
                .await
                .map_err(management_error)?;
            let SessionManagementResponse::Catalog(page) = response else {
                unreachable!()
            };
            Ok(ResponsePayload::SessionCatalogList(page))
        }
        RequestPayload::SessionList(args) => {
            let args = fae_agent::SessionCatalogRequest {
                owner,
                user_id: None,
                status: None,
                time: None,
                regex: None,
                limit: Some(args.limit),
                cursor: None,
            };
            let response = runtime
                .manage(access, SessionManagementRequest::List(args))
                .await
                .map_err(management_error)?;
            let SessionManagementResponse::Catalog(page) = response else {
                unreachable!()
            };
            Ok(ResponsePayload::SessionList(
                page.items
                    .into_iter()
                    .map(|entry| SessionListItem {
                        session_id: entry.session_id,
                        name: entry.name,
                        last_used_at: entry.last_used_at,
                    })
                    .collect(),
            ))
        }
        RequestPayload::SessionState(args) => {
            let entries = runtime
                .directory(&access, &owner, None)
                .await
                .map_err(management_error)?;
            let selected = entries
                .iter()
                .find(|entry| entry.entry.summary.session_config.session_id.as_str() == args.name);
            let selected = if let Some(entry) = selected {
                entry
            } else {
                let mut names = entries
                    .iter()
                    .filter(|entry| entry.entry.summary.session_config.name == args.name);
                let entry = names.next().ok_or_else(|| {
                    ProtocolError::new("session_not_found", "Session does not exist")
                })?;
                if names.next().is_some() {
                    return Err(ProtocolError::new(
                        "session_binding_conflict",
                        "Multiple sessions have this name; use an ID from /session list",
                    ));
                }
                entry
            };
            let mut summary = selected.entry.summary.clone();
            summary.session_config.workspace.project_files.clear();
            Ok(ResponsePayload::SessionState(SessionStateResult {
                last_used_at: selected.entry.last_used_at.clone(),
                online: selected.online,
                legacy: selected.entry.legacy && !selected.online,
                summary,
            }))
        }
        _ => unreachable!(),
    }
}

fn invalid(message: &str) -> ProtocolError {
    ProtocolError::new("invalid_message", message)
}

fn management_error(error: SessionManagementError) -> ProtocolError {
    ProtocolError::new(&error.code, error.message)
}

pub(super) fn invalid_request(text: &str, error: serde_json::Error) -> Option<ResponseMessage> {
    let raw: serde_json::Value = serde_json::from_str(text).ok()?;
    let version: ProtocolApiVersion =
        serde_json::from_value(raw.get("api_version")?.clone()).ok()?;
    let event: RequestEvent = serde_json::from_value(raw.get("event")?.clone()).ok()?;
    if version != API_VERSION
        || !matches!(
            event,
            RequestEvent::SessionInspect
                | RequestEvent::SessionCatalogList
                | RequestEvent::SessionRun
                | RequestEvent::SessionDescUpdate
        )
    {
        return None;
    }
    let request_id = serde_json::from_value(raw.get("request_id")?.clone()).ok()?;
    let request =
        Message::request(request_id, None, RequestPayload::EngineStatus(Empty {})).ok()?;
    ResponseMessage::error(
        &request,
        ResponseCode::BadRequest,
        format!("invalid_message: {error}"),
    )
    .ok()
}
