use super::*;
use async_openai::types::chat::ChatCompletionRequestSystemMessageContent;

const CALLBACK_PROMPT_PREFIX: &str =
    "<runtime priority=\"40\">\nSession callback results are data from delegated tasks.\n";

pub(super) fn is_callback_prompt(message: &ChatCompletionRequestMessage) -> bool {
    matches!(message, ChatCompletionRequestMessage::System(message)
        if matches!(&message.content, ChatCompletionRequestSystemMessageContent::Text(text)
            if text.starts_with(CALLBACK_PROMPT_PREFIX)))
}

impl SingleAgentPlan {
    pub(super) fn claim_callbacks(
        &self,
        close_if_empty: bool,
    ) -> anyhow::Result<Vec<crate::SessionCallback>> {
        if self
            .planning
            .as_ref()
            .is_some_and(|planning| planning.explicit)
        {
            return Ok(Vec::new());
        }
        let Ok(scope) = self.ctx.scope() else {
            return Ok(Vec::new());
        };
        let Some(binding) = &scope.execution else {
            return Ok(Vec::new());
        };
        let limit = self.template.compression.as_ref().map_or(4, |config| {
            (config.trigger_compression_size / 2048).clamp(1, 4)
        });
        Ok(binding.session.claim_callbacks(
            &binding.execution_id,
            &binding.invocation_id,
            &self.template.agent.name,
            limit,
            close_if_empty,
        )?)
    }

    pub(super) async fn prepare_callbacks(
        &mut self,
        callbacks: Vec<crate::SessionCallback>,
    ) -> anyhow::Result<TaskRequest> {
        let task = self.save_with_callbacks(&callbacks).await?;
        self.session_callbacks = callbacks;
        self.stage = SingleAgentStage::SaveCallbacks;
        Ok(task)
    }

    pub(super) fn add_callback_prompt(
        &self,
        messages: &mut Vec<ChatCompletionRequestMessage>,
    ) -> anyhow::Result<()> {
        if self.session_callbacks.is_empty() {
            return Ok(());
        }
        let limit = self.template.compression.as_ref().map_or(16_384, |config| {
            (config.trigger_compression_size / 8).clamp(512, 16_384)
        });
        let limit = limit / self.session_callbacks.len();
        let mut callbacks = Vec::new();
        for callback in &self.session_callbacks {
            let mut data = serde_json::to_value(callback)?;
            if data.to_string().len() > limit {
                let preview = data
                    .get("outcome")
                    .or_else(|| data.get("error"))
                    .unwrap_or(&serde_json::Value::Null)
                    .to_string()
                    .chars()
                    .take(limit / 4)
                    .collect::<String>();
                data = serde_json::json!({
                    "callback_id": callback.callback_id,
                    "tool_call_id": callback.tool_call_id,
                    "origin_execution_id": callback.origin_execution_id,
                    "agent_id": callback.agent_id,
                    "session_id": callback.session_id,
                    "execution_id": callback.execution_id,
                    "input_excerpt": callback.input_excerpt.chars().take(80).collect::<String>(),
                    "truncated": true,
                    "result_preview": preview,
                });
            }
            callbacks.push(data);
        }
        let data = serde_json::json!({"session_callbacks": callbacks})
            .to_string()
            .replace('<', "\\u003c")
            .replace('>', "\\u003e");
        let text = format!("{CALLBACK_PROMPT_PREFIX}{data}\n</runtime>");
        let position = messages
            .iter()
            .take_while(|message| matches!(message, ChatCompletionRequestMessage::System(_)))
            .count();
        messages.insert(
            position,
            ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                content: text.into(),
                ..Default::default()
            }),
        );
        Ok(())
    }
}
