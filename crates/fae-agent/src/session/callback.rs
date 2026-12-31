use serde::{Deserialize, Serialize};

use super::{
    ExecutionId, ExecutionOutcome, ExecutionView, InvocationId, RequestId, SessionChannelAccess,
    SessionId, SessionRunAccepted, SessionRunRequest, Timestamp, UserId,
};
use crate::protocol::ErrorInfo;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCallback {
    pub callback_id: RequestId,
    pub tool_call_id: String,
    pub origin_execution_id: ExecutionId,
    pub agent_id: String,
    pub session_id: SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<ExecutionId>,
    pub input_excerpt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ExecutionOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCallbackRecord {
    pub result: SessionCallback,
    pub caller_agent_id: String,
    pub origin_invocation_id: InvocationId,
    pub input_request_id: RequestId,
    pub root: bool,
    pub workspace: String,
    pub workspace_grant: String,
    pub channel: Option<SessionChannelAccess>,
    pub registered_at: Timestamp,
    pub origin_succeeded: bool,
    pub origin_stopped: bool,
    pub processed: bool,
    pub cleared: bool,
    #[serde(default)]
    pub acknowledged: bool,
    #[serde(default)]
    pub history_committed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<SessionCallbackRemote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_resume_attempt: Option<ExecutionId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCallbackRemote {
    pub endpoint: String,
    pub service_id: String,
}

impl SessionCallbackRecord {
    pub fn delegation_key(&self) -> SessionDelegationKey {
        SessionDelegationKey {
            session_id: self.result.session_id.clone(),
            callback_id: self.result.callback_id.clone(),
            input_request_id: self.input_request_id.clone(),
        }
    }

    pub fn ready(&self) -> bool {
        self.history_committed || self.result.outcome.is_some() || self.result.error.is_some()
    }

    pub fn may_resume(&self) -> bool {
        self.root
            && self.origin_succeeded
            && !self.origin_stopped
            && !self.processed
            && !self.cleared
            && self.ready()
    }
}

/// Admission and terminal facts retained independently of the most recent execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDelegatedExecution {
    pub callback_id: RequestId,
    pub execution: ExecutionView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    #[serde(default)]
    pub acknowledged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<super::ExecutionUsage>,
}

pub const SESSION_DELEGATION_ROUTE: &str = "/api/0.1.0/delegation/session";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDelegationScope {
    pub user_id: UserId,
    pub agent_id: String,
    pub channel: Option<SessionChannelAccess>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDelegationKey {
    pub session_id: SessionId,
    pub callback_id: RequestId,
    pub input_request_id: RequestId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDelegationRequest {
    pub scope: SessionDelegationScope,
    pub operation: SessionDelegationOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionDelegationOperation {
    Run {
        key: SessionDelegationKey,
        run: SessionRunRequest,
        ancestors: Vec<String>,
    },
    Get {
        key: SessionDelegationKey,
    },
    Stop {
        key: SessionDelegationKey,
        execution_id: ExecutionId,
    },
    Acknowledge {
        key: SessionDelegationKey,
        execution_id: ExecutionId,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionDelegationResult {
    Accepted {
        receipt: SessionRunAccepted,
    },
    Execution {
        view: Option<Box<ExecutionView>>,
        usage: Option<super::ExecutionUsage>,
    },
    Done,
}
