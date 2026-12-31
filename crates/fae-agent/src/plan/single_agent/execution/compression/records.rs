use super::*;
use async_openai::types::chat::{
    ChatCompletionRequestAssistantMessageContentPart, ChatCompletionRequestToolMessageContentPart,
};
use serde_json::json;
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::plan::single_agent::execution) enum Origin {
    Summary,
    HistoryUser,
    HistoryAssistant,
    CurrentUser,
    TaskInput,
    Retry,
}

impl Origin {
    pub(in crate::plan::single_agent::execution) fn from_history(
        role: &SessionMessageRole,
    ) -> Self {
        match role {
            SessionMessageRole::User => Self::HistoryUser,
            SessionMessageRole::Summary => Self::Summary,
            SessionMessageRole::Assistant => Self::HistoryAssistant,
            SessionMessageRole::SubAgent => {
                unreachable!("callbacks are excluded from model history")
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Record {
    pub(super) group: usize,
    id: usize,
    body: Value,
}

impl Record {
    fn new(group: usize, body: Value) -> Self {
        Self { group, id: 0, body }
    }

    pub(super) fn encode(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string(&self.body)?)
    }

    pub(super) fn fragment_body(&self) -> Option<Cow<'_, str>> {
        if let Some(text) = self.body["text"].as_str() {
            return Some(Cow::Borrowed(text));
        }
        let args = self.body.get("arguments")?;
        Some(
            args.as_str()
                .map_or_else(|| Cow::Owned(args.to_string()), Cow::Borrowed),
        )
    }

    pub(super) fn fragment(&self, part: usize, text: &str) -> anyhow::Result<String> {
        let source = self.body.as_object().expect("record object");
        let field = if source.contains_key("arguments") {
            "arguments"
        } else {
            "text"
        };
        let mut object: serde_json::Map<_, _> = source
            .iter()
            .filter(|(key, _)| {
                !matches!(key.as_str(), "text" | "arguments")
                    && (part == 1 || key.as_str() != "attachments")
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        object.insert("record_id".into(), json!(self.id));
        object.insert("part".into(), json!(part));
        object.insert("field".into(), json!(field));
        object.insert("text".into(), json!(text));
        Ok(serde_json::to_string(&object)?)
    }

    pub(super) fn current_user(&self) -> bool {
        self.body["kind"] == "current_user"
    }

    pub(super) fn oversized_tool(&self) -> Option<(&str, usize)> {
        (self.body["kind"] == "tool_result").then(|| {
            (
                self.body["call_id"].as_str().expect("tool call ID"),
                self.body["text"].to_string().len(),
            )
        })
    }

    pub(super) fn replace_tool_output(&mut self) {
        self.body["text"] = json!(TOOL_ERROR);
    }
}

fn user_content(content: &ChatCompletionRequestUserMessageContent) -> (String, Vec<Value>) {
    match content {
        ChatCompletionRequestUserMessageContent::Text(text) => (text.clone(), Vec::new()),
        ChatCompletionRequestUserMessageContent::Array(parts) => {
            let mut text = String::new();
            let mut attachments = Vec::new();
            for part in parts {
                let ty = match part {
                    ChatCompletionRequestUserMessageContentPart::Text(part) => {
                        text.push_str(&part.text);
                        continue;
                    }
                    ChatCompletionRequestUserMessageContentPart::ImageUrl(_) => "image",
                    ChatCompletionRequestUserMessageContentPart::InputAudio(_) => "audio",
                    ChatCompletionRequestUserMessageContentPart::File(_) => "file",
                };
                attachments.push(json!({"type": ty, "index": attachments.len() + 1}));
            }
            (text, attachments)
        }
    }
}

fn assistant_text(content: &ChatCompletionRequestAssistantMessageContent) -> String {
    match content {
        ChatCompletionRequestAssistantMessageContent::Text(text) => text.clone(),
        ChatCompletionRequestAssistantMessageContent::Array(parts) => parts
            .iter()
            .map(|part| match part {
                ChatCompletionRequestAssistantMessageContentPart::Text(part) => part.text.as_str(),
                ChatCompletionRequestAssistantMessageContentPart::Refusal(part) => {
                    part.refusal.as_str()
                }
            })
            .collect(),
    }
}

fn tool_text(content: &ChatCompletionRequestToolMessageContent) -> String {
    match content {
        ChatCompletionRequestToolMessageContent::Text(text) => text.clone(),
        ChatCompletionRequestToolMessageContent::Array(parts) => parts
            .iter()
            .map(|part| match part {
                ChatCompletionRequestToolMessageContentPart::Text(part) => part.text.as_str(),
            })
            .collect(),
    }
}

pub(super) fn records(
    messages: &[ChatCompletionRequestMessage],
    originals: &[ChatCompletionRequestMessage],
    origins: &HashMap<usize, Origin>,
) -> Vec<Record> {
    let mut material = Vec::new();
    let mut group = 0;
    let mut matched = HashSet::new();
    let mut call_groups = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        // Hooks return a plain model request. Only carry provenance for
        // known messages; an injected User-role message is not user input.
        let mut matching_origin = || {
            let is_match = |i: usize| {
                origins.contains_key(&i) && !matched.contains(&i) && originals[i] == *message
            };
            (index < originals.len() && is_match(index))
                .then_some(index)
                .or_else(|| (0..originals.len()).find(|i| is_match(*i)))
                .and_then(|i| {
                    matched.insert(i);
                    origins.get(&i).copied()
                })
        };
        match message {
            ChatCompletionRequestMessage::User(user) => {
                let origin = matching_origin();
                let kind = match origin {
                    Some(Origin::Summary) => "summary",
                    Some(Origin::HistoryUser) => "history_user",
                    Some(Origin::CurrentUser) => "current_user",
                    Some(Origin::TaskInput) => "task_input",
                    Some(Origin::Retry) => continue,
                    _ => "hook_message",
                };
                group += 1;
                let (mut text, attachments) = user_content(&user.content);
                if origin == Some(Origin::Summary) {
                    text = text
                        .strip_prefix("Compressed conversation context:\n")
                        .unwrap_or(&text)
                        .to_owned();
                }
                let mut body = json!({"kind": kind, "text": text});
                if !attachments.is_empty() {
                    body["attachments"] = json!(attachments);
                }
                material.push(Record::new(group, body));
            }
            ChatCompletionRequestMessage::Assistant(assistant) => {
                if assistant
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty())
                {
                    group += 1;
                }
                if let Some(content) = &assistant.content {
                    let kind = if matching_origin() == Some(Origin::HistoryAssistant) {
                        "history_assistant"
                    } else {
                        "assistant"
                    };
                    material.push(Record::new(
                        group,
                        json!({"kind":kind,"text":assistant_text(content)}),
                    ));
                }
                for call in assistant.tool_calls.iter().flatten() {
                    let (id, body) = match call {
                        ChatCompletionMessageToolCalls::Function(call) => (
                            &call.id,
                            json!({
                                "kind": "tool_call",
                                "call_id": call.id,
                                "name": call.function.name,
                                "arguments": serde_json::from_str::<Value>(&call.function.arguments)
                                    .unwrap_or_else(|_| json!(call.function.arguments)),
                            }),
                        ),
                        ChatCompletionMessageToolCalls::Custom(call) => (
                            &call.id,
                            json!({"kind":"tool_call","call_id":call.id,"name":call.custom_tool.name,"arguments":call.custom_tool.input}),
                        ),
                    };
                    call_groups.insert(id.as_str(), group);
                    material.push(Record::new(group, body));
                }
            }
            ChatCompletionRequestMessage::Tool(tool) => {
                let group = call_groups
                    .get(tool.tool_call_id.as_str())
                    .copied()
                    .unwrap_or(group);
                material.push(Record::new(group, json!({
                    "kind":"tool_result","call_id":tool.tool_call_id,"text":tool_text(&tool.content),
                })));
            }
            // System/Developer messages are instructions or runtime prompts,
            // never conversation material. Legacy function roles are unsupported.
            _ => {}
        }
    }
    for (index, record) in material.iter_mut().enumerate() {
        record.id = index + 1;
    }
    material
}

pub(super) fn tool_groups(
    messages: &[ChatCompletionRequestMessage],
    replaced: &HashSet<String>,
) -> Vec<ChatCompletionRequestMessage> {
    let mut group_ids = HashSet::new();
    for message in messages {
        if let ChatCompletionRequestMessage::Assistant(assistant) = message {
            let ids: Vec<_> = assistant
                .tool_calls
                .iter()
                .flatten()
                .map(|call| match call {
                    ChatCompletionMessageToolCalls::Function(call) => &call.id,
                    ChatCompletionMessageToolCalls::Custom(call) => &call.id,
                })
                .collect();
            if ids.iter().any(|id| replaced.contains(*id)) {
                group_ids.extend(ids);
            }
        }
    }
    messages
        .iter()
        .filter(|message| match message {
            ChatCompletionRequestMessage::Assistant(assistant) => {
                assistant.tool_calls.iter().flatten().any(|call| {
                    let id = match call {
                        ChatCompletionMessageToolCalls::Function(call) => &call.id,
                        ChatCompletionMessageToolCalls::Custom(call) => &call.id,
                    };
                    group_ids.contains(id)
                })
            }
            ChatCompletionRequestMessage::Tool(tool) => group_ids.contains(&tool.tool_call_id),
            _ => false,
        })
        .cloned()
        .collect()
}
