use std::{fmt::Debug, path::PathBuf, sync::Arc};

use serde_json::Value;
use tokio::sync::{
    Mutex,
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};

mod callback;
mod data;
mod execution;
mod handle;
mod id;
mod management;
mod usage;

pub use callback::*;
pub use data::*;
pub use execution::*;
pub use handle::*;
pub use id::*;
pub use management::*;
pub use usage::*;

#[cfg(test)]
mod data_tests;

/// Internal Plan input/output transport, separate from serializable Session data.
#[async_trait::async_trait]
pub trait SessionIo<Out>: Debug + Send + Sync + 'static {
    async fn answer(&self) -> anyhow::Result<Option<Out>>;
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SessionOutput {
    /// Parent plan ID for nested executions.
    pub parament_plan_id: Option<String>,
    /// Current plan ID.
    pub plan_id: Option<String>,
    /// Current workflow node ID.
    pub node_id: Option<String>,
    /// Agent that produced this event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Runtime or event source ID.
    pub runtime_id: Option<String>,
    /// Output event type.
    pub input_type: String,
    /// Event-specific output data.
    pub output: Value,
}

impl SessionOutput {
    pub fn kind(&self) -> &str {
        &self.input_type
    }

    pub fn is_terminal(&self) -> bool {
        match self.input_type.as_str() {
            "node_completed" => {
                self.parament_plan_id.is_none()
                    && self
                        .output
                        .get("finished")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            }
            "completed" | "failed" => self.parament_plan_id.is_none(),
            _ => false,
        }
    }

    pub fn event_data(&self) -> serde_json::Result<SessionEventData> {
        deserialize_event_data(serde_json::json!({
            "type": self.input_type,
            "data": self.output,
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionMessageRole {
    User,
    Assistant,
    Summary,
    #[serde(rename = "sub_agent")]
    SubAgent,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "SessionMessageWire", into = "SessionMessageWire")]
pub struct SessionMessage {
    pub role: SessionMessageRole,
    pub content: String,
    pub images: Option<Vec<String>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SessionMessageWire {
    role: SessionMessageRole,
    content: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    images: Option<Vec<String>>,
}

impl TryFrom<SessionMessageWire> for SessionMessage {
    type Error = serde_json::Error;

    fn try_from(wire: SessionMessageWire) -> std::result::Result<Self, Self::Error> {
        let content = if wire.role == SessionMessageRole::SubAgent {
            let callback: SessionCallback = serde_json::from_value(wire.content)?;
            serde_json::to_string(&callback)?
        } else {
            serde_json::from_value(wire.content)?
        };
        Ok(Self {
            role: wire.role,
            content,
            images: wire.images,
        })
    }
}

impl From<SessionMessage> for SessionMessageWire {
    fn from(message: SessionMessage) -> Self {
        let content = if message.role == SessionMessageRole::SubAgent {
            serde_json::from_str(&message.content)
                .unwrap_or(serde_json::Value::String(message.content))
        } else {
            serde_json::Value::String(message.content)
        };
        Self {
            role: message.role,
            content,
            images: message.images,
        }
    }
}

impl SessionMessage {
    pub fn sub_agent(callback: &SessionCallback) -> serde_json::Result<Self> {
        Ok(Self {
            role: SessionMessageRole::SubAgent,
            content: serde_json::to_string(callback)?,
            images: None,
        })
    }

    pub fn callback(&self) -> Option<SessionCallback> {
        (self.role == SessionMessageRole::SubAgent)
            .then(|| serde_json::from_str(&self.content).ok())
            .flatten()
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: SessionMessageRole::User,
            content: content.into(),
            images: None,
        }
    }

    pub fn user_with_images(content: impl Into<String>, images: Vec<String>) -> Self {
        Self {
            role: SessionMessageRole::User,
            content: content.into(),
            images: (!images.is_empty()).then_some(images),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: SessionMessageRole::Assistant,
            content: content.into(),
            images: None,
        }
    }

    pub fn summary(content: impl Into<String>) -> Self {
        Self {
            role: SessionMessageRole::Summary,
            content: content.into(),
            images: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SessionEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(rename = "name")]
    pub source: String,
    #[serde(flatten)]
    pub data: SessionEventData,
}

impl SessionEvent {
    pub fn single_agent(turn_id: u64, source: impl Into<String>, data: SessionEventData) -> Self {
        Self {
            workflow_id: None,
            parent_agent_name: None,
            node_id: None,
            turn_id: Some(turn_id),
            agent_name: None,
            source: source.into(),
            data,
        }
    }

    pub fn single_agent_for(
        agent_name: impl Into<String>,
        turn_id: u64,
        source: impl Into<String>,
        data: SessionEventData,
    ) -> Self {
        Self {
            workflow_id: None,
            parent_agent_name: None,
            node_id: None,
            turn_id: Some(turn_id),
            agent_name: Some(agent_name.into()),
            source: source.into(),
            data,
        }
    }

    pub fn workflow(
        workflow_id: impl Into<String>,
        node_id: impl Into<String>,
        data: SessionEventData,
    ) -> Self {
        let node_id = node_id.into();
        Self {
            workflow_id: Some(workflow_id.into()),
            parent_agent_name: None,
            source: node_id.clone(),
            node_id: Some(node_id),
            turn_id: None,
            agent_name: None,
            data,
        }
    }

    pub fn in_workflow(
        workflow_id: impl Into<String>,
        node_id: impl Into<String>,
        turn_id: u64,
        source: impl Into<String>,
        data: SessionEventData,
    ) -> Self {
        Self {
            workflow_id: Some(workflow_id.into()),
            parent_agent_name: None,
            node_id: Some(node_id.into()),
            turn_id: Some(turn_id),
            agent_name: None,
            source: source.into(),
            data,
        }
    }

    pub fn agent_in_workflow(
        workflow_id: impl Into<String>,
        node_id: impl Into<String>,
        agent_name: impl Into<String>,
        turn_id: u64,
        source: impl Into<String>,
        data: SessionEventData,
    ) -> Self {
        Self {
            workflow_id: Some(workflow_id.into()),
            parent_agent_name: None,
            node_id: Some(node_id.into()),
            turn_id: Some(turn_id),
            agent_name: Some(agent_name.into()),
            source: source.into(),
            data,
        }
    }

    pub fn nested_agent(
        parent_agent_name: impl Into<String>,
        agent_name: impl Into<String>,
        turn_id: u64,
        source: impl Into<String>,
        data: SessionEventData,
    ) -> Self {
        Self {
            workflow_id: None,
            parent_agent_name: Some(parent_agent_name.into()),
            node_id: None,
            turn_id: Some(turn_id),
            agent_name: Some(agent_name.into()),
            source: source.into(),
            data,
        }
    }

    pub fn kind(&self) -> &'static str {
        self.data.kind()
    }

    pub fn event_type(&self) -> &str {
        self.data.event_type()
    }

    pub fn name(&self) -> &str {
        &self.source
    }

    pub fn turn_id(&self) -> Option<u64> {
        self.turn_id
    }

    pub fn is_terminal(&self) -> bool {
        if self.workflow_id.is_some() || self.parent_agent_name.is_some() {
            matches!(
                self.data,
                SessionEventData::NodeCompleted { finished: true, .. }
                    | SessionEventData::Failed { .. } if self.turn_id.is_none()
            )
        } else {
            matches!(
                self.data,
                SessionEventData::Completed { .. } | SessionEventData::Failed { .. }
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEventData {
    ModelResponseStarted {
        response_id: String,
    },
    ModelResponseEnded {
        response_id: String,
        disposition: ModelResponseDisposition,
    },
    NodeCompleted {
        output: Value,
        finished: bool,
    },
    TurnStarted {
        input: String,
    },
    UserInput {
        content: String,
    },
    ModelOutput {
        response_id: Option<String>,
        content: String,
    },
    ModelReasoning {
        content: String,
    },
    CompressionStarted {
        estimated_tokens: usize,
        trigger_compression_size: usize,
    },
    CompressionCompleted {
        content: String,
    },
    ToolCall {
        call_id: String,
        arguments: String,
    },
    ToolOutput {
        call_id: String,
        output: String,
        completed: bool,
    },
    Completed {
        content: String,
    },
    Failed {
        error: String,
    },
    Custom {
        event_type: String,
        content: Value,
    },
}

impl SessionEventData {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ModelResponseStarted { .. } => "model_response_started",
            Self::ModelResponseEnded { .. } => "model_response_ended",
            SessionEventData::NodeCompleted { .. } => "node_completed",
            SessionEventData::TurnStarted { .. } => "turn_started",
            SessionEventData::UserInput { .. } => "user_input",
            SessionEventData::ModelOutput { .. } => "model_output",
            SessionEventData::ModelReasoning { .. } => "model_reasoning",
            SessionEventData::CompressionStarted { .. } => "compression_started",
            SessionEventData::CompressionCompleted { .. } => "compression_completed",
            SessionEventData::ToolCall { .. } => "tool_call",
            SessionEventData::ToolOutput { .. } => "tool_output",
            SessionEventData::Completed { .. } => "completed",
            SessionEventData::Failed { .. } => "failed",
            SessionEventData::Custom { .. } => "custom",
        }
    }

    pub fn event_type(&self) -> &str {
        match self {
            Self::Custom { event_type, .. } => event_type,
            _ => self.kind(),
        }
    }

    fn content(&self) -> Value {
        match self {
            Self::ModelResponseStarted { response_id } => {
                serde_json::json!({ "response_id": response_id })
            }
            Self::ModelResponseEnded {
                response_id,
                disposition,
            } => serde_json::json!({ "response_id": response_id, "disposition": disposition }),
            Self::NodeCompleted { output, finished } => {
                serde_json::json!({ "output": output, "finished": finished })
            }
            Self::TurnStarted { input } => serde_json::json!({ "input": input }),
            Self::ModelOutput {
                content,
                response_id,
            } => {
                let mut value = serde_json::json!({ "content": content });
                if let Some(id) = response_id {
                    value["response_id"] = id.clone().into();
                }
                value
            }
            Self::UserInput { content }
            | Self::ModelReasoning { content }
            | Self::CompressionCompleted { content }
            | Self::Completed { content } => serde_json::json!({ "content": content }),
            Self::CompressionStarted {
                estimated_tokens,
                trigger_compression_size,
            } => serde_json::json!({
                "estimated_tokens": estimated_tokens,
                "trigger_compression_size": trigger_compression_size,
            }),
            Self::ToolCall { call_id, arguments } => {
                serde_json::json!({ "call_id": call_id, "arguments": arguments })
            }
            Self::ToolOutput {
                call_id,
                output,
                completed,
            } => serde_json::json!({
                "call_id": call_id,
                "output": output,
                "completed": completed,
            }),
            Self::Failed { error } => serde_json::json!({ "error": error }),
            Self::Custom { content, .. } => content.clone(),
        }
    }
}

impl From<SessionEvent> for SessionOutput {
    fn from(event: SessionEvent) -> Self {
        let SessionEvent {
            workflow_id,
            parent_agent_name,
            node_id,
            turn_id,
            agent_name,
            source,
            data,
        } = event;
        let parent_plan_id = workflow_id.or(parent_agent_name);
        let (parament_plan_id, plan_id) = match (parent_plan_id, turn_id) {
            (Some(workflow_id), Some(turn_id)) => (Some(workflow_id), Some(turn_id.to_string())),
            (Some(workflow_id), None) => (None, Some(workflow_id)),
            (None, Some(turn_id)) => (None, Some(turn_id.to_string())),
            (None, None) => (None, None),
        };
        Self {
            parament_plan_id,
            plan_id,
            node_id,
            agent_name,
            runtime_id: Some(source),
            input_type: data.event_type().to_string(),
            output: data.content(),
        }
    }
}

impl serde::Serialize for SessionEventData {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;

        let mut state = serializer.serialize_struct("SessionEventData", 2)?;
        state.serialize_field("type", self.event_type())?;
        state.serialize_field("data", &self.content())?;
        state.end()
    }
}

impl<'de> serde::Deserialize<'de> for SessionEventData {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
        deserialize_event_data(value).map_err(serde::de::Error::custom)
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum KnownSessionEventData {
    ModelResponseStarted {
        response_id: String,
    },
    ModelResponseEnded {
        response_id: String,
        disposition: ModelResponseDisposition,
    },
    NodeCompleted {
        output: Value,
        #[serde(default)]
        finished: bool,
    },
    TurnStarted {
        input: String,
    },
    UserInput {
        content: String,
    },
    ModelOutput {
        #[serde(default)]
        response_id: Option<String>,
        content: String,
    },
    ModelReasoning {
        content: String,
    },
    CompressionStarted {
        estimated_tokens: usize,
        trigger_compression_size: usize,
    },
    CompressionCompleted {
        content: String,
    },
    ToolCall {
        call_id: String,
        arguments: String,
    },
    ToolOutput {
        call_id: String,
        output: String,
        completed: bool,
    },
    Completed {
        content: String,
    },
    Failed {
        error: String,
    },
}

impl From<KnownSessionEventData> for SessionEventData {
    fn from(data: KnownSessionEventData) -> Self {
        match data {
            KnownSessionEventData::ModelResponseStarted { response_id } => {
                Self::ModelResponseStarted { response_id }
            }
            KnownSessionEventData::ModelResponseEnded {
                response_id,
                disposition,
            } => Self::ModelResponseEnded {
                response_id,
                disposition,
            },
            KnownSessionEventData::NodeCompleted { output, finished } => {
                Self::NodeCompleted { output, finished }
            }
            KnownSessionEventData::TurnStarted { input } => Self::TurnStarted { input },
            KnownSessionEventData::UserInput { content } => Self::UserInput { content },
            KnownSessionEventData::ModelOutput {
                content,
                response_id,
            } => Self::ModelOutput {
                content,
                response_id,
            },
            KnownSessionEventData::ModelReasoning { content } => Self::ModelReasoning { content },
            KnownSessionEventData::CompressionStarted {
                estimated_tokens,
                trigger_compression_size,
            } => Self::CompressionStarted {
                estimated_tokens,
                trigger_compression_size,
            },
            KnownSessionEventData::CompressionCompleted { content } => {
                Self::CompressionCompleted { content }
            }
            KnownSessionEventData::ToolCall { call_id, arguments } => {
                Self::ToolCall { call_id, arguments }
            }
            KnownSessionEventData::ToolOutput {
                call_id,
                output,
                completed,
            } => Self::ToolOutput {
                call_id,
                output,
                completed,
            },
            KnownSessionEventData::Completed { content } => Self::Completed { content },
            KnownSessionEventData::Failed { error } => Self::Failed { error },
        }
    }
}

fn deserialize_event_data(value: Value) -> serde_json::Result<SessionEventData> {
    let Value::Object(mut event) = value else {
        return Err(serde::de::Error::custom(
            "session event data must be an object",
        ));
    };
    let event_type = event
        .remove("type")
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| serde::de::Error::missing_field("type"))?;

    let is_known = matches!(
        event_type.as_str(),
        "node_completed"
            | "model_response_started"
            | "model_response_ended"
            | "turn_started"
            | "user_input"
            | "model_output"
            | "model_reasoning"
            | "compression_started"
            | "compression_completed"
            | "tool_call"
            | "tool_output"
            | "completed"
            | "failed"
    );

    if let Some(content) = event.remove("data") {
        if !is_known {
            return Ok(SessionEventData::Custom {
                event_type,
                content,
            });
        }
        let Value::Object(mut content) = content else {
            return Err(serde::de::Error::custom(format!(
                "data for built-in event type `{event_type}` must be an object"
            )));
        };
        content.insert("type".to_string(), Value::String(event_type));
        return serde_json::from_value::<KnownSessionEventData>(Value::Object(content))
            .map(Into::into);
    }

    // Accept the original flat representation when reading persisted or in-flight events.
    if event_type == "custom" {
        let event_type = event
            .remove("event_type")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(|| serde::de::Error::missing_field("event_type"))?;
        let content = event
            .remove("content")
            .ok_or_else(|| serde::de::Error::missing_field("content"))?;
        return Ok(SessionEventData::Custom {
            event_type,
            content,
        });
    }
    if !is_known {
        return Ok(SessionEventData::Custom {
            event_type,
            content: Value::Object(event),
        });
    }

    event.insert("type".to_string(), Value::String(event_type));
    serde_json::from_value::<KnownSessionEventData>(Value::Object(event)).map(Into::into)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelResponseDisposition {
    ToolCalls,
    Final,
    Continue,
    Discarded,
    Failed,
}

#[derive(Debug, Clone)]
pub(crate) struct SessionOutputChannel {
    inner: Arc<SessionOutputChannelInner>,
}

#[derive(Debug)]
struct SessionOutputChannelInner {
    sender: UnboundedSender<SessionOutput>,
    receiver: Mutex<UnboundedReceiver<SessionOutput>>,
    plugin_pending: std::sync::atomic::AtomicUsize,
}

impl SessionOutputChannel {
    pub(crate) fn new() -> Self {
        let (sender, receiver) = unbounded_channel();
        Self {
            inner: Arc::new(SessionOutputChannelInner {
                sender,
                receiver: Mutex::new(receiver),
                plugin_pending: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    pub(crate) fn emit(&self, output: SessionOutput) -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        let plugin = output.input_type == "plugin_message";
        if plugin {
            self.inner
                .plugin_pending
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                    (count < 64).then_some(count + 1)
                })
                .map_err(|_| anyhow::anyhow!("SessionBusy: plugin message queue is full"))?;
        }
        match self.inner.sender.send(output) {
            Ok(()) => Ok(()),
            Err(error) => {
                if plugin {
                    self.inner.plugin_pending.fetch_sub(1, Ordering::AcqRel);
                }
                Err(anyhow::anyhow!("send session output failed: {error}"))
            }
        }
    }

    pub(crate) async fn answer(&self) -> Option<SessionOutput> {
        let output = self.inner.receiver.lock().await.recv().await;
        if output
            .as_ref()
            .is_some_and(|o| o.input_type == "plugin_message")
        {
            self.inner
                .plugin_pending
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
        output
    }

    pub(crate) async fn drain(&self) -> Vec<SessionOutput> {
        let mut receiver = self.inner.receiver.lock().await;
        let mut outputs = Vec::new();
        while let Ok(output) = receiver.try_recv() {
            if output.input_type == "plugin_message" {
                self.inner
                    .plugin_pending
                    .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
            outputs.push(output);
        }
        outputs
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionQuery {
    pub agent_id: String,
    pub user_id: String,
    pub session_id: String,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

impl SessionQuery {
    pub fn new(
        agent_id: impl Into<String>,
        user_id: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            user_id: user_id.into(),
            session_id: session_id.into(),
            limit: None,
            offset: None,
        }
    }

    pub fn with_page(
        agent_id: impl Into<String>,
        user_id: impl Into<String>,
        session_id: impl Into<String>,
        limit: impl Into<Option<usize>>,
        offset: impl Into<Option<usize>>,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            user_id: user_id.into(),
            session_id: session_id.into(),
            limit: limit.into(),
            offset: offset.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SessionRequest {
    Add {
        agent_id: String,
        user_id: String,
        session_id: String,
        messages: Vec<SessionMessage>,
    },
    Delete {
        agent_id: String,
        user_id: String,
        session_id: String,
    },
    Query {
        agent_id: String,
        user_id: String,
        session_id: String,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        offset: Option<usize>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SessionResponse {
    Added {
        path: PathBuf,
        added: usize,
    },
    Deleted {
        path: PathBuf,
        existed: bool,
    },
    History {
        path: PathBuf,
        messages: Vec<SessionMessage>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn plugin_output_queue_is_bounded_and_consumption_restores_capacity() {
        let channel = SessionOutputChannel::new();
        let message = || {
            SessionOutput::from(SessionEvent::single_agent_for(
                "fae",
                1,
                "plugin",
                SessionEventData::Custom {
                    event_type: "plugin_message".into(),
                    content: json!({"text":"progress"}),
                },
            ))
        };
        for _ in 0..64 {
            channel.emit(message()).unwrap();
        }
        assert!(
            channel
                .emit(message())
                .unwrap_err()
                .to_string()
                .contains("SessionBusy")
        );
        channel.answer().await.unwrap();
        channel.emit(message()).unwrap();
        assert_eq!(channel.drain().await.len(), 64);
        channel.emit(message()).unwrap();
    }

    #[test]
    fn custom_event_uses_its_type_and_supports_arbitrary_content() {
        let event = SessionEvent::workflow(
            "workflow",
            "node",
            SessionEventData::Custom {
                event_type: "progress".to_string(),
                content: json!({"percent": 50}),
            },
        );

        assert_eq!(event.kind(), "custom");
        assert_eq!(event.event_type(), "progress");
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
                "workflow_id": "workflow",
                "node_id": "node",
                "name": "node",
                "type": "progress",
                "data": {"percent": 50}
            })
        );
        assert_eq!(
            serde_json::from_value::<SessionEvent>(serde_json::to_value(&event).unwrap()).unwrap(),
            event
        );
    }

    #[test]
    fn event_deserializes_from_legacy_flat_format() {
        let event = serde_json::from_value::<SessionEvent>(json!({
            "turn_id": 7,
            "name": "read_file",
            "type": "tool_call",
            "call_id": "call-1",
            "arguments": "{}"
        }))
        .unwrap();

        assert_eq!(
            event.data,
            SessionEventData::ToolCall {
                call_id: "call-1".to_string(),
                arguments: "{}".to_string(),
            }
        );
    }

    #[test]
    fn unknown_event_type_deserializes_as_custom() {
        for content in [
            Value::Null,
            json!(true),
            json!(42),
            json!("ready"),
            json!([1, 2, 3]),
            json!({"percent": 50}),
        ] {
            let event = serde_json::from_value::<SessionEvent>(json!({
                "name": "worker",
                "type": "metric",
                "data": content
            }))
            .unwrap();

            assert_eq!(event.kind(), "custom");
            assert_eq!(event.event_type(), "metric");
            assert_eq!(
                event.data,
                SessionEventData::Custom {
                    event_type: "metric".to_string(),
                    content,
                }
            );
        }
    }

    #[test]
    fn custom_event_deserializes_from_legacy_flat_format() {
        let event = serde_json::from_value::<SessionEvent>(json!({
            "name": "worker",
            "type": "custom",
            "event_type": "progress",
            "content": {"percent": 50}
        }))
        .unwrap();

        assert_eq!(event.event_type(), "progress");
        assert_eq!(
            event.data,
            SessionEventData::Custom {
                event_type: "progress".to_string(),
                content: json!({"percent": 50}),
            }
        );
    }

    #[test]
    fn session_message_round_trips_images() {
        let message = SessionMessage::user_with_images(
            "describe this",
            vec!["https://example.com/image.png".to_string()],
        );
        let value = serde_json::to_value(&message).unwrap();

        assert_eq!(
            serde_json::from_value::<SessionMessage>(value).unwrap(),
            message
        );
    }

    #[test]
    fn nested_event_maps_to_common_session_output() {
        let output = SessionOutput::from(SessionEvent::in_workflow(
            "parent-plan",
            "agent-node",
            7,
            "model",
            SessionEventData::ModelOutput {
                response_id: None,
                content: "hello".to_string(),
            },
        ));

        assert_eq!(output.parament_plan_id.as_deref(), Some("parent-plan"));
        assert_eq!(output.plan_id.as_deref(), Some("7"));
        assert_eq!(output.node_id.as_deref(), Some("agent-node"));
        assert_eq!(output.runtime_id.as_deref(), Some("model"));
        assert_eq!(output.input_type, "model_output");
        assert_eq!(
            output.event_data().unwrap(),
            SessionEventData::ModelOutput {
                response_id: None,
                content: "hello".to_string()
            }
        );
        assert!(!output.is_terminal());
    }
}
