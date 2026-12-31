use std::{cmp::Reverse, collections::HashMap, path::PathBuf, sync::Arc};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, FixedOffset};
use fae_agent::*;
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::SessionRuntime;
use crate::SessionCatalogEntry;

type Result<T> = std::result::Result<T, SessionManagementError>;

/// These facts are constructed by an authenticated host; management payloads do not carry them.
#[derive(Debug, Clone)]
pub struct SessionAccess {
    pub user_id: UserId,
    pub metadata_admin: bool,
    pub origin: SessionOrigin,
    pub channel: Option<SessionChannelAccess>,
    pub legacy_lark_directory: bool,
    pub workspace: Option<PathBuf>,
    pub inherited_workspace: Option<PathBuf>,
    pub owner: Option<SessionOwner>,
    pub request_id: Option<RequestId>,
    pub run_fingerprint: Option<String>,
    pub expected_execution: Option<ExecutionId>,
    pub ancestor_agents: Vec<String>,
    pub delegation: Option<SessionDelegationAccess>,
}

#[derive(Debug, Clone)]
pub struct SessionDelegationAccess {
    pub callback_id: RequestId,
    pub new_session_id: Option<SessionId>,
    pub service_id: Option<String>,
}

pub struct SessionDirectoryEntry {
    pub entry: SessionCatalogEntry,
    pub online: bool,
    pub active_workspace: Option<String>,
}

#[async_trait::async_trait]
pub trait SessionManagementHost: Send + Sync {
    fn online_sessions(
        &self,
        owner: &SessionOwner,
        user: Option<&UserId>,
    ) -> Vec<SessionDirectoryEntry>;

    fn can_read_session(
        &self,
        access: &SessionAccess,
        owner: &SessionOwner,
        entry: &SessionCatalogEntry,
    ) -> bool;

    fn track_callbacks(&self, owner: &SessionOwner, key: &SessionKey);

    async fn manage_session(
        self: Arc<Self>,
        access: SessionAccess,
        request: SessionManagementRequest,
    ) -> Result<SessionManagementResponse>;

    async fn manage_delegation(
        self: Arc<Self>,
        access: &SessionAccess,
        operation: &SessionDelegationOperation,
    ) -> Result<SessionDelegationResult>;
}

fn invalid(message: impl std::fmt::Display) -> SessionManagementError {
    SessionManagementError::new("invalid_message", message)
}

fn storage(message: impl std::fmt::Display) -> SessionManagementError {
    SessionManagementError::new("storage_failed", message)
}

fn key(entry: &SessionCatalogEntry) -> (SessionId, UserId) {
    (
        entry.summary.session_config.session_id.clone(),
        entry.summary.user_info.user_id.clone(),
    )
}

fn time(timestamp: &Timestamp) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(timestamp.as_str()).expect("validated timestamp")
}

type SortKey = (Reverse<DateTime<FixedOffset>>, SessionId, UserId);

fn sort_key(entry: &SessionCatalogEntry) -> SortKey {
    let (session_id, user_id) = key(entry);
    (Reverse(time(&entry.last_used_at)), session_id, user_id)
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct CursorScope {
    caller: UserId,
    channel: Option<SessionChannelAccess>,
    origin: SessionOrigin,
    owner: SessionOwner,
    user: Option<UserId>,
    status: Option<SessionStatus>,
    time: Option<SessionTimeRange>,
    regex: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    scope: CursorScope,
    position: SortKey,
}

fn user_scope<'a>(
    access: &'a SessionAccess,
    user: Option<&'a UserId>,
) -> Result<Option<&'a UserId>> {
    if access.metadata_admin {
        return Ok(user);
    }
    if user.is_some_and(|user| user != &access.user_id) {
        return Err(SessionManagementError::new(
            "forbidden",
            "Session queries are limited to your user",
        ));
    }
    Ok(Some(&access.user_id))
}

impl SessionRuntime {
    pub(crate) async fn manage_delegation(
        &self,
        access: &SessionAccess,
        operation: &SessionDelegationOperation,
    ) -> Result<SessionDelegationResult> {
        self.management_host()?
            .manage_delegation(access, operation)
            .await
    }

    pub fn track_callbacks(&self, owner: &SessionOwner, key: &SessionKey) -> Result<()> {
        self.management_host()?.track_callbacks(owner, key);
        Ok(())
    }

    fn management_host(&self) -> Result<Arc<dyn SessionManagementHost>> {
        self.management_host
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| {
                SessionManagementError::new(
                    "session_management_unavailable",
                    "Session Runtime has no service host",
                )
            })
    }

    /// Resolve the access scope before reading disk or looking up online entries.
    pub async fn directory(
        &self,
        access: &SessionAccess,
        owner: &SessionOwner,
        user: Option<&UserId>,
    ) -> Result<Vec<SessionDirectoryEntry>> {
        let user = user_scope(access, user)?;
        let host = self.management_host()?;
        let disk = {
            let home = self.host_dir().to_owned();
            let target = owner.id().to_owned();
            let user = user.cloned();
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let runtime = Self::with_host_dir(home);
                let users = match user {
                    Some(user) => vec![user],
                    None => runtime.session_users(&target)?,
                };
                let mut entries = Vec::new();
                for user in users {
                    entries.extend(
                        runtime
                            .session_catalog(&target, user.as_str())?
                            .into_entries(),
                    );
                }
                Ok(entries)
            })
            .await
            .map_err(storage)?
            .map_err(storage)?
        };
        let mut merged = disk
            .into_iter()
            .filter(|entry| {
                entry.owner.as_ref().map_or_else(
                    || {
                        let target = SessionOwner::from(&entry.summary.session_config.target);
                        entry.legacy || &target == owner || target.id() != owner.id()
                    },
                    |saved| saved == owner,
                )
            })
            .map(|entry| {
                (
                    key(&entry),
                    SessionDirectoryEntry {
                        entry,
                        online: false,
                        active_workspace: None,
                    },
                )
            })
            .collect::<HashMap<_, _>>();
        for online in host.online_sessions(owner, user) {
            merged.insert(key(&online.entry), online);
        }
        Ok(merged
            .into_values()
            .filter(|entry| host.can_read_session(access, owner, &entry.entry))
            .collect())
    }

    pub async fn manage(
        &self,
        access: SessionAccess,
        request: SessionManagementRequest,
    ) -> Result<SessionManagementResponse> {
        use SessionManagementRequest::*;
        match request {
            Get(query) => {
                if !matches!(
                    (&query.session_id, &query.name),
                    (Some(_), None) | (None, Some(_))
                ) || query.name.as_ref().is_some_and(|name| {
                    name.trim().is_empty() || name.chars().any(char::is_control)
                }) {
                    return Err(invalid("Provide exactly one session ID or nonempty name"));
                }
                let entries = self
                    .directory(&access, &query.owner, query.user_id.as_ref())
                    .await?;
                let mut found = entries.into_iter().filter(|entry| {
                    let config = &entry.entry.summary.session_config;
                    if let Some(id) = &query.session_id {
                        &config.session_id == id
                    } else {
                        query.name.as_ref() == Some(&config.name)
                    }
                });
                let entry = found.next().ok_or_else(|| {
                    SessionManagementError::new("session_not_found", "Session does not exist")
                })?;
                if found.next().is_some() {
                    return Err(SessionManagementError::new(
                        "session_binding_conflict",
                        "Multiple sessions match; provide user_id and session_id",
                    ));
                }
                Ok(SessionManagementResponse::Metadata(Box::new(
                    entry
                        .entry
                        .metadata(query.owner, entry.online, entry.active_workspace),
                )))
            }
            List(query) => self
                .list_metadata(&access, query)
                .await
                .map(SessionManagementResponse::Catalog),
            Run(request) => self
                .run(access, request)
                .await
                .map(SessionManagementResponse::Run),
            request => {
                self.management_host()?
                    .manage_session(access, request)
                    .await
            }
        }
    }

    pub async fn run(
        &self,
        access: SessionAccess,
        request: SessionRunRequest,
    ) -> Result<SessionRunAccepted> {
        for (field, value) in [
            ("agent_id", &request.agent_id),
            ("name", &request.name),
            ("desc", &request.desc),
        ] {
            if value.as_ref().is_some_and(|value| value.trim().is_empty()) {
                return Err(invalid(format!("{field} must be nonempty")));
            }
        }
        if request.session_id.is_none() {
            if request.steer {
                return Err(invalid("Steering requires session_id"));
            }
            if request.agent_id.is_none() {
                return Err(invalid("Creating a session requires agent_id"));
            }
        }
        match self
            .management_host()?
            .manage_session(access, SessionManagementRequest::Run(request))
            .await?
        {
            SessionManagementResponse::Run(receipt) => Ok(receipt),
            _ => Err(SessionManagementError::new(
                "internal_error",
                "Expected Session run receipt",
            )),
        }
    }

    async fn list_metadata(
        &self,
        access: &SessionAccess,
        query: SessionCatalogRequest,
    ) -> Result<SessionCatalogPage> {
        let limit = query.limit.unwrap_or(10);
        if !(1..=100).contains(&limit) {
            return Err(invalid("Session list limit must be 1–100"));
        }
        let user = user_scope(access, query.user_id.as_ref())?;
        let (from, to) = query
            .time
            .as_ref()
            .map(|range| (range.from.as_ref().map(time), range.to.as_ref().map(time)))
            .unwrap_or_default();
        if from.zip(to).is_some_and(|(from, to)| from >= to) {
            return Err(invalid("Session time range must have from < to"));
        }
        let regex = query
            .regex
            .as_deref()
            .map(Regex::new)
            .transpose()
            .map_err(invalid)?;
        let scope = CursorScope {
            caller: access.user_id.clone(),
            channel: access.channel.clone(),
            origin: access.origin,
            owner: query.owner.clone(),
            user: user.cloned(),
            status: query.status,
            time: query.time,
            regex: query.regex,
        };
        let cursor = query
            .cursor
            .map(|value| {
                if value.len() > 64 * 1024 {
                    return Err(invalid("Invalid session cursor"));
                }
                let bytes = URL_SAFE_NO_PAD
                    .decode(value)
                    .map_err(|_| invalid("Invalid session cursor"))?;
                let cursor: Cursor = serde_json::from_slice(&bytes)
                    .map_err(|_| invalid("Invalid session cursor"))?;
                if cursor.scope != scope {
                    return Err(invalid("Session cursor belongs to a different query"));
                }
                Ok(cursor.position)
            })
            .transpose()?;
        let mut entries = self
            .directory(access, &query.owner, query.user_id.as_ref())
            .await?
            .into_iter()
            .filter_map(|entry| {
                let used = time(&entry.entry.last_used_at);
                if from.is_some_and(|from| used < from) || to.is_some_and(|to| used >= to) {
                    return None;
                }
                let position = sort_key(&entry.entry);
                if cursor.as_ref().is_some_and(|last| &position <= last) {
                    return None;
                }
                let metadata =
                    entry
                        .entry
                        .metadata(query.owner.clone(), entry.online, entry.active_workspace);
                if query.status.is_some_and(|status| status != metadata.status)
                    || regex.as_ref().is_some_and(|regex| {
                        !regex.is_match(&format!(
                            "{}\n{}",
                            metadata.name,
                            metadata.desc.as_deref().unwrap_or_default()
                        ))
                    })
                {
                    return None;
                }
                Some((position, metadata))
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        let next_cursor = if entries.len() > limit {
            let cursor = Cursor {
                scope,
                position: entries[limit - 1].0.clone(),
            };
            Some(
                URL_SAFE_NO_PAD
                    .encode(serde_json::to_vec(&cursor).expect("serializable session cursor")),
            )
        } else {
            None
        };
        Ok(SessionCatalogPage {
            items: entries
                .into_iter()
                .take(limit)
                .map(|(_, metadata)| metadata)
                .collect(),
            next_cursor,
        })
    }
}
