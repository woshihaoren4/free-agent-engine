use super::*;
use fae_agent::{
    ContextScope, ExecutionView, SessionResponse, SingleAgentSource, UserMemoryResponse,
};
use fae_engine::UserMemoryRuntime;
use std::time::Duration;

impl Actor {
    // Keep the shared request cache independent of connection capabilities.
    pub(super) async fn send_response(
        &self,
        request: &Message,
        out: &Outbound,
        mut response: ResponseMessage,
    ) {
        if out.metrics != MetricsCapability::None
            && request.event == MessageEvent::Request(RequestEvent::SessionExecutionGet)
            && let Ok(Some(ResponsePayload::SessionExecutionGet(result))) =
                response.decode_for(request)
            && let Some(view) = &result.execution
            && view.status.is_terminal()
            && result
                .acceptance
                .as_ref()
                .is_none_or(|fact| fact.execution_id.as_ref() == Some(&view.execution_id))
            && let Some(metrics) = self.execution_metrics(view, out.metrics).await
        {
            response.payload["metrics"] = serde_json::to_value(metrics).expect("metrics serialize");
        }
        out.send(ServerFrame::Response(response));
    }

    async fn execution_metrics(
        &self,
        execution: &ExecutionView,
        capability: MetricsCapability,
    ) -> Option<ExecutionMetrics> {
        let (usage, context_valid) = self
            .coordinator
            .as_ref()?
            .terminal_metrics(&execution.execution_id)?;
        let mut metrics = ExecutionMetrics {
            usage,
            ..Default::default()
        };
        if capability != MetricsCapability::Full || !context_valid {
            return Some(metrics);
        }

        let config = self.summary().session_config;
        let PlanTarget::Agent { agent_id } = &config.target else {
            return Some(metrics);
        };
        if config.target != execution.target
            || config.workspace.root != execution.effective.workspace
        {
            return Some(metrics);
        }

        let source = match &self.target {
            DefinitionTarget::Agent { source } if agent_id == &self.key.target => source.clone(),
            _ => SingleAgentSource::AgentId(agent_id.clone()),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        if let Ok(Ok(definition)) =
            tokio::time::timeout_at(deadline, self.builder.load_config(&source)).await
        {
            metrics.max_context_tokens = definition
                .0
                .model
                .max_context_tokens
                .map(|limit| limit.get());
            metrics.next_context_tokens = tokio::time::timeout_at(
                deadline,
                self.preview_chat_context(&config, &source, definition),
            )
            .await
            .ok()
            .and_then(Result::ok);
        }
        Some(metrics)
    }

    async fn preview_chat_context(
        &self,
        config: &SessionConfig,
        source: &SingleAgentSource,
        definition: (fae_agent::SingleAgentConfig, String),
    ) -> anyhow::Result<u64> {
        let agent_id = config.target.definition_id();
        let workspace = Path::new(&config.workspace.root);
        let engine = &self.engine.as_ref().expect("initialized session").engine;
        let mut scope = ContextScope::root(self.key.user.clone());
        scope.workspace = Some(workspace.into());
        scope.agent_id = Some(agent_id.into());
        scope.prompt_preview = true;
        let ctx = engine.ctx_with_scope(scope)?;
        let history = SessionRuntime::with_host_dir(&self.registry.home);
        let memories = UserMemoryRuntime::with_host_dir(&self.registry.home);
        let (history, memories) = tokio::try_join!(
            history.query(agent_id, &self.key.user, &self.key.session),
            memories.query(&self.key.user),
        )?;
        let SessionResponse::History { messages, .. } = history else {
            anyhow::bail!("expected stored history");
        };
        let UserMemoryResponse::Memories { memories, .. } = memories else {
            anyhow::bail!("expected stored memories");
        };
        let document = if let Some(directory) = config
            .plan_file_dir
            .as_deref()
            .filter(|dir| !dir.trim().is_empty())
        {
            Some(
                find_plan_document(
                    directory.into(),
                    agent_id,
                    &self.key.user,
                    &self.key.session,
                )
                .await?,
            )
        } else {
            None
        };
        self.builder
            .preview_chat_context(
                engine.rt(),
                &ctx,
                source,
                definition,
                config,
                (&messages, &memories),
                document.as_ref(),
                async |prompt| {
                    super::super::workspace::append_workspace_prompt(workspace, prompt).await
                },
            )
            .await
    }
}
