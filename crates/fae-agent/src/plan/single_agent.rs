use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, RwLock as StdRwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::Context;
use async_openai::types::chat::{
    ChatCompletionMessageToolCall, ChatCompletionMessageToolCallChunk,
    ChatCompletionMessageToolCalls, ChatCompletionRequestAssistantMessage,
    ChatCompletionRequestAssistantMessageContent, ChatCompletionRequestMessage,
    ChatCompletionRequestMessageContentPartImage, ChatCompletionRequestMessageContentPartText,
    ChatCompletionRequestSystemMessage, ChatCompletionRequestToolMessage,
    ChatCompletionRequestToolMessageContent, ChatCompletionRequestUserMessage,
    ChatCompletionRequestUserMessageContent, ChatCompletionRequestUserMessageContentPart,
    ChatCompletionTools, CreateChatCompletionRequest, FinishReason, FunctionCall, FunctionObject,
    ImageDetail, ImageUrl,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;
use tokio_stream::StreamExt;
use wd_tools::Base64StdEncode;

use super::single_agent_todo::SingleAgentTodoPlan;
use crate::AgentMode as SingleAgentMode;
use crate::{
    CompositeSingleAgentHook, Ctx, McpQuery, McpRequest, McpResponse, McpToolInfo, ModelResponse,
    Plan, PlanBuilderWithEnv, PlanNext, RT, SessionEvent, SessionEventData, SessionIo,
    SessionMessage, SessionMessageRole, SessionOutput, SessionOutputChannel, SessionRequest,
    SessionResponse, SingleAgentHook, SingleAgentHookBuilder, SingleAgentHookContext, SkillInfo,
    SkillQuery, TaskMeta, TaskReq, TaskRequest, TaskResp, TaskResponse, TaskType, ToolInvocation,
    ToolRequest, ToolRespItem, ToolResponse, UserMemory, UserMemoryRequest, UserMemoryResponse,
    WorkflowActionRequest, WorkflowActionResponse, WorkflowMetadata,
};

/// Prepared local Agent input. Public requests use protocol::Content.
#[derive(Debug, Clone, Default)]
pub struct AgentInput {
    pub text: String,
    pub images: Option<Vec<String>>,
}

impl AgentInput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: None,
        }
    }
    pub fn with_images(mut self, images: Vec<String>) -> Self {
        self.images = (!images.is_empty()).then_some(images);
        self
    }

    pub async fn from_content(
        content: &crate::protocol::Content,
        workspace_grant: Option<&Path>,
    ) -> Result<Self, crate::SessionManagementError> {
        use crate::{SessionManagementError as Error, protocol::ContentBlock};
        let mut text = String::new();
        let mut images = Vec::new();
        for block in content {
            match block {
                ContentBlock::Text { text: part } => text.push_str(part),
                ContentBlock::Resource { resource }
                    if resource.media_type.starts_with("image/") =>
                {
                    let uri = &resource.uri;
                    if uri.starts_with("http://")
                        || uri.starts_with("https://")
                        || uri.starts_with("data:image/")
                    {
                        images.push(uri.clone());
                        continue;
                    }
                    let mut path = PathBuf::from(uri.strip_prefix("file://").unwrap_or(uri));
                    if !path.is_absolute() {
                        return Err(Error::new(
                            "invalid_message",
                            "Resource path must be absolute",
                        ));
                    }
                    if let Some(root) = workspace_grant {
                        path = tokio::fs::canonicalize(path)
                            .await
                            .map_err(|e| Error::new("invalid_message", e))?;
                        if !path.starts_with(root) {
                            return Err(Error::new(
                                "forbidden",
                                "Image is outside the authorized workspace",
                            ));
                        }
                    }
                    let file = tokio::fs::File::open(&path)
                        .await
                        .map_err(|e| Error::new("invalid_message", e))?;
                    if !file
                        .metadata()
                        .await
                        .map_err(|e| Error::new("invalid_message", e))?
                        .is_file()
                    {
                        return Err(Error::new(
                            "invalid_message",
                            "Image resource must be a file",
                        ));
                    }
                    images.push(path.to_string_lossy().into_owned());
                }
                _ => {
                    return Err(Error::new(
                        "invalid_message",
                        "Agent input supports text and image resources",
                    ));
                }
            }
        }
        if text.trim().is_empty() && images.is_empty() {
            return Err(Error::new("invalid_message", "Input cannot be empty"));
        }
        Ok(Self::text(text).with_images(images))
    }

    pub async fn portable_content(self) -> anyhow::Result<crate::protocol::Content> {
        use crate::protocol::{ContentBlock, ResourceRef};
        let mut input = vec![ContentBlock::Text { text: self.text }];
        for image in self.images.into_iter().flatten() {
            let uri = message::resolve_image_url(&image).await?;
            input.push(ContentBlock::Resource {
                resource: ResourceRef {
                    media_type: uri
                        .strip_prefix("data:")
                        .and_then(|uri| uri.split_once(';'))
                        .map_or("image/*", |(media_type, _)| media_type)
                        .to_string(),
                    uri,
                    name: None,
                },
            });
        }
        Ok(input)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleAgentInfo {
    pub name: String,
    #[serde(default)]
    pub desc: String,
    pub user_id: String,
    pub session_id: String,
    #[serde(default)]
    pub metadata: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleAgentModelConfig {
    pub model: String,
    #[serde(default)]
    pub image_detail: ImageDetail,
    #[serde(default = "default_history_turns")]
    pub history_turns: usize,
    #[serde(default = "default_max_completion_tokens")]
    pub max_completion_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_tokens: Option<std::num::NonZeroU64>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default = "default_max_tool_iterations")]
    pub max_tool_iterations: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleAgentCompressionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default = "default_trigger_compression_size")]
    pub trigger_compression_size: usize,
    pub max_context_tokens: usize,
    #[serde(default = "default_compression_completion_tokens")]
    pub max_completion_tokens: u32,
    #[serde(default = "default_compression_segments")]
    pub max_segments: usize,
}

impl Default for SingleAgentCompressionConfig {
    fn default() -> Self {
        Self {
            model: None,
            trigger_compression_size: default_trigger_compression_size(),
            max_context_tokens: 128_000,
            max_completion_tokens: default_compression_completion_tokens(),
            max_segments: default_compression_segments(),
        }
    }
}

fn default_compression() -> Option<SingleAgentCompressionConfig> {
    Some(SingleAgentCompressionConfig::default())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleAgentConfig {
    pub agent: SingleAgentInfo,
    #[serde(deserialize_with = "deserialize_model_config")]
    pub model: SingleAgentModelConfig,
    #[serde(default = "default_compression")]
    pub compression: Option<SingleAgentCompressionConfig>,
    #[serde(default)]
    pub prompt_sections: Vec<PromptSection>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub skills: Vec<SkillQuery>,
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    #[serde(default, deserialize_with = "sub_agent::deserialize_sub_agents")]
    pub sub_agents: Vec<SubAgentConfig>,
    #[serde(default)]
    pub sub_agent_mode: SubAgentMode,
    #[serde(default)]
    pub workflows: Vec<String>,
}

fn deserialize_model_config<'de, D>(deserializer: D) -> Result<SingleAgentModelConfig, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    if value.get("compression_model").is_some() || value.get("trigger_compression_size").is_some() {
        return Err(serde::de::Error::custom(
            "remove model.compression_model and model.trigger_compression_size; to keep custom settings, move them to compression.model and compression.trigger_compression_size and set compression.max_context_tokens to the compression model's context limit",
        ));
    }
    SingleAgentModelConfig::deserialize(value).map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSection {
    pub tag: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SingleAgentSource {
    AgentId(String),
    Paths { config: PathBuf, prompt: PathBuf },
}

mod sub_agent;
use sub_agent::SubAgentRoute;
pub use sub_agent::{
    CloudDelegationConfig, CloudSubAgent, CloudToken, SubAgentConfig, SubAgentMode,
};

const fn default_max_tool_iterations() -> usize {
    128
}

const fn default_trigger_compression_size() -> usize {
    32_000
}

const fn default_compression_completion_tokens() -> u32 {
    1_024
}

const fn default_compression_segments() -> usize {
    3
}

const fn default_history_turns() -> usize {
    DEFAULT_HISTORY_TURNS
}

const fn default_max_completion_tokens() -> Option<u32> {
    Some(32_000)
}

const MAX_EMPTY_MODEL_RETRIES: usize = 1;
const EMPTY_MODEL_RETRY_PROMPT: &str = "Your previous response ended without assistant output. \
Continue the task from the available context and return either a tool call or a final answer. \
Use existing tool results and avoid repeating completed operations with external effects solely because this response was empty.";
const IMAGE_TOKEN_COST_ENV: &str = "FAE_IMAGE_TOKEN_COST";
const DEFAULT_IMAGE_TOKEN_COST: usize = 1_280;

pub const COMPRESSION_TASK_TYPE: &str = "workflow.compression";
pub const DEFAULT_HISTORY_TURNS: usize = 10;
pub const DEFAULT_USER_ID: &str = "master";
const AGENT_TOOL_NAME: &str = "agent";
pub const SESSION_TOOL_NAME: &str = "session";
pub use builder::session_tool_definition;
const WORKFLOW_TOOL_NAME: &str = "workflow";
#[cfg(test)]
const MEMORY_UPDATE_TOOL_NAME: &str = "memory_update";
const TODO_TOOL_NAME: &str = "todo";

#[derive(Debug, Clone)]
pub struct AgentToolInvocation {
    agent_id: String,
    source: SubAgentRoute,
    parent_agent_name: String,
    ancestor_agents: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SessionToolInvocation {
    pub caller_agent_id: String,
    pub ancestors: Vec<String>,
    pub mode: SubAgentMode,
    pub call_id: String,
    pub delegate: Option<AgentToolInvocation>,
}

impl AgentToolInvocation {
    fn for_sub_agent(
        agent_id: String,
        source: SubAgentRoute,
        parent_agent_name: String,
        ancestor_agents: Vec<String>,
    ) -> Self {
        Self {
            agent_id,
            source,
            parent_agent_name,
            ancestor_agents,
        }
    }

    pub fn is_cloud(&self) -> bool {
        matches!(&self.source, SubAgentRoute::Cloud(_))
    }

    pub fn cloud_target(&self, agent_id: &str) -> anyhow::Result<Option<&CloudSubAgent>> {
        anyhow::ensure!(
            self.agent_id == agent_id,
            "agent `{agent_id}` is not configured"
        );
        Ok(match &self.source {
            SubAgentRoute::Local(_) => None,
            SubAgentRoute::Cloud(target) => Some(target),
        })
    }

    pub fn into_env(
        self,
        ctx: &Ctx,
        agent_id: &str,
        input: String,
    ) -> anyhow::Result<(SingleAgentEnv, CommonSession)> {
        anyhow::ensure!(
            self.agent_id == agent_id,
            "agent `{agent_id}` is not configured"
        );
        let SubAgentRoute::Local(source) = self.source else {
            anyhow::bail!("cloud sub-agent cannot run as a local Agent");
        };
        let scope = ctx.scope()?;
        if let Some(binding) = &scope.execution {
            let (env, session) =
                SingleAgentEnv::new_with_user_id(source, input, scope.user.user_id.clone());
            let env = env
                .with_session_id(binding.session.key().session_id.to_string())
                .with_ancestor_agents(self.ancestor_agents);
            return Ok((env, session));
        }
        let (env, session) = SingleAgentEnv::new_with_parent_agent(
            source,
            input,
            ctx.scope()?
                .session
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("agent invocation requires caller session"))?
                .session
                .clone(),
            self.parent_agent_name,
        );
        Ok((env.with_ancestor_agents(self.ancestor_agents), session))
    }
}

#[derive(Debug)]
pub struct SingleAgentEnv {
    pub source: SingleAgentSource,
    pub input: String,
    pub images: Vec<String>,
    pub user_id: String,
    /// `None` or an empty string uses the standard flow.
    pub mode: Option<String>,
    planning: Option<PlanningContext>,
    session_id: Option<String>,
    ancestor_agents: Vec<String>,
    session: CommonSession,
}

impl SingleAgentEnv {
    pub fn from_agent_id(
        agent_id: impl Into<String>,
        input: impl Into<String>,
    ) -> (Self, CommonSession) {
        Self::new(SingleAgentSource::AgentId(agent_id.into()), input)
    }

    pub fn from_agent_id_with_user_id(
        agent_id: impl Into<String>,
        input: impl Into<String>,
        user_id: impl Into<String>,
    ) -> (Self, CommonSession) {
        Self::new_with_user_id(SingleAgentSource::AgentId(agent_id.into()), input, user_id)
    }

    pub fn from_paths(
        config: impl Into<PathBuf>,
        prompt: impl Into<PathBuf>,
        input: impl Into<String>,
    ) -> (Self, CommonSession) {
        Self::new(
            SingleAgentSource::Paths {
                config: config.into(),
                prompt: prompt.into(),
            },
            input,
        )
    }

    pub fn new(source: SingleAgentSource, input: impl Into<String>) -> (Self, CommonSession) {
        Self::new_with_user_id(source, input, DEFAULT_USER_ID)
    }

    pub fn new_with_user_id(
        source: SingleAgentSource,
        input: impl Into<String>,
        user_id: impl Into<String>,
    ) -> (Self, CommonSession) {
        let user_id = user_id.into();
        let session = CommonSession::new();
        session.set_user_id(user_id.clone());
        (
            Self {
                source,
                input: input.into(),
                images: Vec::new(),
                user_id,
                mode: None,
                planning: None,
                session_id: None,
                ancestor_agents: Vec::new(),
                session: session.clone(),
            },
            session,
        )
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_user_id(mut self, user_id: impl Into<String>) -> Self {
        let user_id = user_id.into();
        self.user_id = user_id.clone();
        self.session.set_user_id(user_id);
        self
    }

    pub fn with_mode(mut self, mode: impl Into<String>) -> Self {
        self.mode = Some(mode.into());
        self
    }

    pub fn with_planning_context(mut self, context: PlanningContext) -> Self {
        self.planning = Some(context);
        self
    }

    pub fn with_images(mut self, images: Vec<String>) -> Self {
        self.images = images;
        self
    }

    pub fn with_ancestor_agents(mut self, ancestor_agents: Vec<String>) -> Self {
        self.ancestor_agents = ancestor_agents;
        self
    }

    pub fn session(&self) -> CommonSession {
        self.session.clone()
    }

    pub fn new_with_session(
        source: SingleAgentSource,
        input: impl Into<String>,
        workflow_session: CommonSession,
        workflow_id: impl Into<String>,
        node_id: impl Into<String>,
    ) -> (Self, CommonSession) {
        let session = CommonSession::new_in_workflow(workflow_session, workflow_id, node_id);
        let user_id = session.user_id();
        (
            Self {
                source,
                input: input.into(),
                images: Vec::new(),
                user_id,
                mode: None,
                planning: None,
                session_id: None,
                ancestor_agents: Vec::new(),
                session: session.clone(),
            },
            session,
        )
    }

    pub fn new_with_parent_agent(
        source: SingleAgentSource,
        input: impl Into<String>,
        parent_session: CommonSession,
        parent_agent_name: impl Into<String>,
    ) -> (Self, CommonSession) {
        let session = CommonSession::new_in_agent(parent_session, parent_agent_name);
        let user_id = session.user_id();
        (
            Self {
                source,
                input: input.into(),
                images: Vec::new(),
                user_id,
                mode: None,
                planning: None,
                session_id: None,
                ancestor_agents: Vec::new(),
                session: session.clone(),
            },
            session,
        )
    }
}

mod builder;
mod chat_input;
mod execution;
#[doc(hidden)]
pub use execution::compression::{CompressionSegmentOutcome, CompressionSegmentRequest};
mod message;
mod planning;
mod session;

pub(in crate::plan) use builder::CallableRoute;
pub use builder::SingleAgentPlanBuilder;
pub(in crate::plan) use execution::{SingleAgentPlan, SingleAgentTemplate};
pub use planning::{
    PlanDocument, PlanningContext, PlanningHost, create_plan_document, find_plan_document,
    plan_filename_suffix,
};
pub use session::CommonSession;

use builder::*;
use execution::*;
use message::*;
use planning::{PLAN_TOOL_NAME, PlanningTurn};

/// Priorities are assigned by source, never by user-supplied section names.
pub mod prompt_priority {
    pub const PLANNING: u8 = 100;
    pub const SETTING: u8 = 100;
    pub const CONFIG: u8 = 90;
    pub const SKILLS: u8 = 80;
    pub const WORKSPACE: u8 = 70;
    pub const USER_MEMORY: u8 = 60;
    pub const CATALOG: u8 = 50;
    pub const RUNTIME: u8 = 40;
}
use prompt_priority as priority;
