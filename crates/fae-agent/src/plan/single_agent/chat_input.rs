use super::*;

pub(super) fn history_start(template: &SingleAgentTemplate, history: &[SessionMessage]) -> usize {
    let history_start = history
        .len()
        .saturating_sub(template.model.history_turns.saturating_mul(2));
    let summary_start = history
        .iter()
        .rposition(|message| message.role == SessionMessageRole::Summary)
        .unwrap_or(0);
    history_start.max(summary_start)
}

pub(super) async fn baseline(
    ctx: &Ctx,
    template: &SingleAgentTemplate,
    history: &[SessionMessage],
    memories: &[UserMemory],
    preview: bool,
    augment_prompt: impl AsyncFnOnce(String) -> anyhow::Result<String>,
) -> anyhow::Result<Vec<ChatCompletionRequestMessage>> {
    let start = history_start(template, history);
    let mut prompt = template.prompt.clone();
    if let Some(runtime) = &template.runtime_context {
        let environment = runtime_environment(ctx, template, history.len() - start, start).await;
        append_prompt_section(
            &mut prompt,
            "runtime",
            priority::RUNTIME,
            runtime.to_prompt_with_environment(environment)?,
        )?;
    }
    let prompt = augment_prompt(prompt_with_user_memory(&prompt, memories)?).await?;
    let mut messages = Vec::with_capacity(history.len() - start + 1);
    if !prompt.is_empty() {
        messages.push(ChatCompletionRequestMessage::System(
            ChatCompletionRequestSystemMessage {
                content: prompt.into(),
                ..Default::default()
            },
        ));
    }
    for message in &history[start..] {
        messages.push(if preview {
            message::preview_history_message(message, &template.model.image_detail).await?
        } else {
            session_message_to_chat(message, &template.model.image_detail).await?
        });
    }
    Ok(messages)
}
