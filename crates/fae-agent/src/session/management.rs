use serde::{Deserialize, Deserializer, Serialize};

use super::{
    ExecutionId, ExecutionOptions, ExecutionStatus, ExecutionView, PlanTarget, RequestId,
    SessionId, Timestamp,
};
use crate::{
    UserInfo,
    protocol::{
        ConfigUpdateRequest, Content, ConversationPage, ExecutionStopResult, SessionCreateRequest,
    },
};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionOwner {
    Agent { agent_id: String },
    Workflow { workflow_id: String },
    PluginPlan { plan_id: String },
}

impl SessionOwner {
    pub fn id(&self) -> &str {
        match self {
            Self::Agent { agent_id } => agent_id,
            Self::Workflow { workflow_id } => workflow_id,
            Self::PluginPlan { plan_id } => plan_id,
        }
    }
}

impl From<&PlanTarget> for SessionOwner {
    fn from(target: &PlanTarget) -> Self {
        match target {
            PlanTarget::Agent { agent_id } => Self::Agent {
                agent_id: agent_id.clone(),
            },
            PlanTarget::Workflow { workflow_id } => Self::Workflow {
                workflow_id: workflow_id.clone(),
            },
            PlanTarget::PluginPlan { plan_id, .. } => Self::PluginPlan {
                plan_id: plan_id.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    New,
    Running,
    Waiting,
    Archived,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOrigin {
    Tui,
    Lark,
    Sdk,
    Timer,
    SessionTool,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChannelAccess {
    pub app_id: String,
    pub tenant_key: String,
    pub chat_type: String,
    pub chat_id: String,
    pub thread_id: String,
}

#[derive(Debug, Clone)]
pub struct SessionToolContext {
    pub owner: SessionOwner,
    pub origin: SessionOrigin,
    pub channel: Option<SessionChannelAccess>,
    pub metadata_admin: bool,
    pub workspace_grant: std::path::PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTurnCount {
    pub accepted: u64,
    pub exact: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionExecutionSummary {
    pub execution_id: ExecutionId,
    pub status: ExecutionStatus,
    pub started_at: Option<Timestamp>,
    pub ended_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEnvironment {
    pub origin: SessionOrigin,
    pub workspace: String,
    pub options: ExecutionOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_workspace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub session_id: SessionId,
    pub owner: SessionOwner,
    pub user_info: UserInfo,
    pub target: SessionOwner,
    pub name: String,
    pub desc: Option<String>,
    pub status: SessionStatus,
    pub active_execution: Option<SessionExecutionSummary>,
    pub latest_execution: Option<SessionExecutionSummary>,
    pub online: bool,
    pub turn_count: SessionTurnCount,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub last_used_at: Timestamp,
    pub environment: SessionEnvironment,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionGetRequest {
    pub owner: SessionOwner,
    pub session_id: Option<SessionId>,
    pub name: Option<String>,
    pub user_id: Option<super::UserId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionTimeRange {
    pub from: Option<Timestamp>,
    pub to: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCatalogRequest {
    pub owner: SessionOwner,
    pub user_id: Option<super::UserId>,
    pub status: Option<SessionStatus>,
    pub time: Option<SessionTimeRange>,
    pub regex: Option<String>,
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCatalogPage {
    pub items: Vec<SessionMetadata>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRunRequest {
    pub session_id: Option<SessionId>,
    pub agent_id: Option<String>,
    pub input: Content,
    #[serde(default)]
    pub steer: bool,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub desc: Option<String>,
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRunAccepted {
    pub session_id: SessionId,
    pub execution_id: ExecutionId,
    pub accepted: bool,
    pub steered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDescUpdateRequest {
    #[serde(deserialize_with = "Option::deserialize")]
    pub desc: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionMetadataUpdate {
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub desc: Option<Option<String>>,
    #[serde(default)]
    pub archive: bool,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(de: D) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

#[derive(Debug, Clone)]
pub enum SessionManagementRequest {
    Get(SessionGetRequest),
    List(SessionCatalogRequest),
    Create(SessionCreateRequest),
    Open(SessionCreateRequest),
    Update {
        session_id: SessionId,
        metadata: SessionMetadataUpdate,
        defaults: ConfigUpdateRequest,
    },
    Rename {
        session_id: SessionId,
        name: String,
    },
    Archive {
        session_id: SessionId,
    },
    UpdateDesc {
        session_id: SessionId,
        desc: Option<String>,
    },
    Run(SessionRunRequest),
    Stop {
        session_id: SessionId,
        execution_id: ExecutionId,
        reason: Option<String>,
    },
    ExecutionGet {
        session_id: SessionId,
        execution_id: Option<ExecutionId>,
    },
    History {
        session_id: SessionId,
        offset: usize,
        limit: usize,
        include_sub_agent: bool,
    },
    ClearHistory {
        session_id: SessionId,
    },
    Clean {
        session_id: SessionId,
    },
}

#[derive(Debug, Clone)]
pub enum SessionManagementResponse {
    Metadata(Box<SessionMetadata>),
    Catalog(SessionCatalogPage),
    Run(SessionRunAccepted),
    Stop(ExecutionStopResult),
    Execution(Option<ExecutionView>),
    History(ConversationPage),
    Cleared,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{code}: {message}")]
pub struct SessionManagementError {
    pub code: String,
    pub message: String,
}

impl SessionManagementError {
    pub fn new(code: impl Into<String>, message: impl std::fmt::Display) -> Self {
        Self {
            code: code.into(),
            message: message.to_string(),
        }
    }
}

#[derive(Debug, Default)]
pub struct SessionAdmission {
    pub request_id: Option<RequestId>,
    pub run_fingerprint: Option<String>,
    pub workspace_grant: Option<std::path::PathBuf>,
    pub delegation: Option<RequestId>,
    pub delegation_service: Option<String>,
    pub callback_continuation: bool,
    pub ancestor_agents: Vec<String>,
    pub automatic_name: Option<String>,
    pub title: Option<String>,
    pub desc: Option<String>,
}
