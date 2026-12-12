use super::*;

#[derive(Debug, Clone)]
pub(in crate::plan) struct SingleAgentTemplate {
    pub(in crate::plan) agent: SingleAgentInfo,
    pub(in crate::plan) prompt: String,
    pub(in crate::plan) runtime_context: Option<SingleAgentRuntimeContext>,
    pub(in crate::plan) runtime: Option<RT>,
    pub(in crate::plan) execution_mode: &'static str,
    pub(in crate::plan) model: SingleAgentModelConfig,
    pub(in crate::plan) tool_definitions: Vec<ChatCompletionTools>,
    pub(in crate::plan) tool_routes: HashMap<String, CallableRoute>,
    pub(in crate::plan) ancestor_agents: Vec<String>,
    pub(in crate::plan) hook: Arc<dyn SingleAgentHook>,
}

#[derive(Debug, Clone)]
enum PendingCallKind {
    Tool,
    Mcp,
}

#[derive(Debug)]
struct PendingCall {
    call_id: String,
    tool_name: String,
    kind: PendingCallKind,
    enters_todo_mode: bool,
}

#[derive(Debug, Deserialize)]
struct SubAgentCall {
    agent_id: String,
    input: String,
}

#[derive(Debug, Deserialize)]
struct WorkflowCall {
    workflow_id: String,
}

#[derive(Debug)]
enum SingleAgentStage {
    Memory,
    History,
    Compression,
    Model,
    Tools { remaining: usize },
    Save,
}

type ToolCompletionFormatter = fn(&str) -> anyhow::Result<String>;

#[derive(Debug)]
struct TerminalToolCompletion {
    tool_name: String,
    output_formatter: ToolCompletionFormatter,
}

#[derive(Debug)]
pub(in crate::plan) struct SingleAgentPlan {
    id: String,
    ctx: Ctx,
    template: SingleAgentTemplate,
    planning: Option<PlanningTurn>,
    input: String,
    query_prepared: bool,
    images: Vec<String>,
    turn_id: u64,
    session: CommonSession,
    stage: SingleAgentStage,
    user_memory: Vec<UserMemory>,
    messages: Vec<ChatCompletionRequestMessage>,
    additional_history: Vec<SessionMessage>,
    unsaved_messages: Vec<SessionMessage>,
    final_output: String,
    response_id: String,
    model_output_ctx: Option<Ctx>,
    tool_iterations: usize,
    empty_model_retries: usize,
    task_sequence: u64,
    pending_tools: HashMap<String, PendingCall>,
    persist_session: bool,
    terminal_tool_completion: Option<TerminalToolCompletion>,
    pending_terminal_output: Option<String>,
    pending_todo_output: Option<String>,
    todo_ctx: Option<Ctx>,
    todo_plan: Option<Box<SingleAgentTodoPlan>>,
    owns_active_turn: bool,
    finish_on_drop: bool,
}

pub(super) fn build_single_agent_plan(
    ctx: Ctx,
    template: SingleAgentTemplate,
    input: String,
    images: Vec<String>,
    turn_id: u64,
    session: CommonSession,
    mode: Option<SingleAgentMode>,
    planning: Option<PlanningContext>,
) -> Box<dyn Plan> {
    match mode {
        Some(SingleAgentMode::Todo) if images.is_empty() => Box::new(SingleAgentTodoPlan::new(
            ctx, template, input, turn_id, session,
        )),
        Some(SingleAgentMode::Todo) => Box::new(SingleAgentTodoPlan::new_with_images(
            ctx, template, input, images, turn_id, session,
        )),
        None | Some(SingleAgentMode::Plan) => {
            let mut agent = if images.is_empty() {
                SingleAgentPlan::new(ctx, template, input, turn_id, session)
            } else {
                SingleAgentPlan::new_with_images(ctx, template, input, images, turn_id, session)
            };
            agent.planning =
                planning.map(|ctx| PlanningTurn::new(mode == Some(SingleAgentMode::Plan), ctx));
            Box::new(agent)
        }
    }
}

impl SingleAgentPlan {
    pub(super) fn new(
        ctx: Ctx,
        template: SingleAgentTemplate,
        input: String,
        turn_id: u64,
        session: CommonSession,
    ) -> Self {
        Self::new_with_persistence(
            ctx,
            template,
            input,
            Vec::new(),
            turn_id,
            session,
            true,
            Vec::new(),
            None,
        )
    }

    pub(super) fn new_with_images(
        ctx: Ctx,
        template: SingleAgentTemplate,
        input: String,
        images: Vec<String>,
        turn_id: u64,
        session: CommonSession,
    ) -> Self {
        Self::new_with_persistence(
            ctx,
            template,
            input,
            images,
            turn_id,
            session,
            true,
            Vec::new(),
            None,
        )
    }

    pub(in crate::plan) fn new_ephemeral(
        ctx: Ctx,
        template: SingleAgentTemplate,
        input: String,
        turn_id: u64,
        session: CommonSession,
        additional_history: Vec<SessionMessage>,
    ) -> Self {
        Self::new_with_persistence(
            ctx,
            template,
            input,
            Vec::new(),
            turn_id,
            session,
            false,
            additional_history,
            None,
        )
    }

    pub(in crate::plan) fn new_ephemeral_until_tool_completion(
        ctx: Ctx,
        template: SingleAgentTemplate,
        input: String,
        turn_id: u64,
        session: CommonSession,
        additional_history: Vec<SessionMessage>,
        tool_name: impl Into<String>,
        output_formatter: ToolCompletionFormatter,
    ) -> Self {
        Self::new_ephemeral_until_tool_completion_with_images(
            ctx,
            template,
            input,
            Vec::new(),
            turn_id,
            session,
            additional_history,
            tool_name,
            output_formatter,
        )
    }

    pub(in crate::plan) fn new_ephemeral_until_tool_completion_with_images(
        ctx: Ctx,
        template: SingleAgentTemplate,
        input: String,
        images: Vec<String>,
        turn_id: u64,
        session: CommonSession,
        additional_history: Vec<SessionMessage>,
        tool_name: impl Into<String>,
        output_formatter: ToolCompletionFormatter,
    ) -> Self {
        Self::new_with_persistence(
            ctx,
            template,
            input,
            images,
            turn_id,
            session,
            false,
            additional_history,
            Some(TerminalToolCompletion {
                tool_name: tool_name.into(),
                output_formatter,
            }),
        )
    }

    fn new_with_persistence(
        ctx: Ctx,
        template: SingleAgentTemplate,
        input: String,
        images: Vec<String>,
        turn_id: u64,
        session: CommonSession,
        persist_session: bool,
        additional_history: Vec<SessionMessage>,
        terminal_tool_completion: Option<TerminalToolCompletion>,
    ) -> Self {
        let initial_message = SessionMessage::user_with_images(input.clone(), images.clone());
        Self {
            id: format!("single_agent-{}", wd_tools::uuid::v4()),
            ctx,
            template,
            planning: None,
            input,
            // Ephemeral plans contain orchestrator prompts, not a new user input.
            query_prepared: !persist_session,
            images,
            turn_id,
            session,
            stage: SingleAgentStage::Memory,
            user_memory: Vec::new(),
            messages: Vec::new(),
            additional_history,
            unsaved_messages: vec![initial_message],
            final_output: String::new(),
            response_id: String::new(),
            model_output_ctx: None,
            tool_iterations: 0,
            empty_model_retries: 0,
            task_sequence: 0,
            pending_tools: HashMap::new(),
            persist_session,
            terminal_tool_completion,
            pending_terminal_output: None,
            pending_todo_output: None,
            todo_ctx: None,
            todo_plan: None,
            owns_active_turn: true,
            finish_on_drop: false,
        }
    }

    fn hook_context<'a>(&'a self, task_id: Option<&'a str>) -> SingleAgentHookContext<'a> {
        SingleAgentHookContext {
            ctx: &self.ctx,
            plan_id: &self.id,
            turn_id: self.turn_id,
            agent: &self.template.agent,
            task_id,
        }
    }

    async fn emit(&self, source: impl Into<String>, data: SessionEventData) -> anyhow::Result<()> {
        self.emit_with_task(source, data, None).await
    }

    async fn emit_with_task(
        &self,
        source: impl Into<String>,
        data: SessionEventData,
        task_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let source = source.into();
        if let Some(binding) = self
            .ctx
            .scope()
            .ok()
            .and_then(|scope| scope.execution.clone())
        {
            let is_model = matches!(
                data,
                SessionEventData::ModelOutput { .. } | SessionEventData::ModelReasoning { .. }
            );
            let output_ctx = if is_model {
                self.model_output_ctx.as_ref().unwrap_or(&self.ctx)
            } else {
                &self.ctx
            };
            let output_binding = output_ctx
                .scope()?
                .execution
                .clone()
                .unwrap_or(binding.clone());
            let (content, output_id) = match &data {
                SessionEventData::ModelOutput {
                    content,
                    response_id,
                } => (
                    vec![crate::protocol::ContentBlock::Text {
                        text: content.clone(),
                    }],
                    response_id
                        .clone()
                        .unwrap_or_else(|| self.response_id.clone()),
                ),
                SessionEventData::ModelReasoning { content } => (
                    vec![crate::protocol::ContentBlock::Json {
                        value: serde_json::json!({"kind": "reasoning", "text": content}),
                    }],
                    self.response_id.clone(),
                ),
                SessionEventData::ToolCall { call_id, .. }
                | SessionEventData::ToolOutput { call_id, .. } => {
                    let mut value = serde_json::to_value(&data)?;
                    if let Some(task_id) = task_id {
                        value["data"]["task_id"] = serde_json::Value::String(task_id.into());
                    }
                    (
                        vec![crate::protocol::ContentBlock::Json { value }],
                        call_id.clone(),
                    )
                }
                _ => return Ok(()),
            };
            binding.session.report(
                &binding.execution_id,
                crate::ExecutionReport::Output {
                    invocation_id: output_binding.invocation_id,
                    output_id,
                    source: if is_model {
                        crate::protocol::OutputSource::Model
                    } else {
                        crate::protocol::OutputSource::Tool {
                            tool_name: Some(source),
                        }
                    },
                    content,
                },
            )?;
            return Ok(());
        }
        self.session
            .emit_agent(self.turn_id, self.template.agent.name.clone(), source, data)
    }

    fn task<Req: Send + 'static>(&mut self, ty: TaskType, req: Req) -> TaskRequest {
        self.task_sequence += 1;
        TaskReq {
            ctx: self.ctx.clone(),
            meta: TaskMeta {
                id: format!("{}-{}-{}", self.id, self.turn_id, self.task_sequence),
                ty,
                ..Default::default()
            },
            req,
        }
        .into_request()
    }

    async fn tool_task(&mut self, request: ToolRequest) -> anyhow::Result<TaskRequest> {
        let todo_ctx = (request.get_tool_name() == TODO_TOOL_NAME)
            .then(|| self.todo_ctx.clone())
            .flatten();
        self.tool_task_with_context(request, todo_ctx).await
    }

    async fn tool_task_with_context(
        &mut self,
        request: ToolRequest,
        ctx: Option<Ctx>,
    ) -> anyhow::Result<TaskRequest> {
        let mut hook_context = self.hook_context(None);
        if let Some(ctx) = &ctx {
            hook_context.ctx = ctx;
        }
        let request = self
            .template
            .hook
            .on_tools_req(&hook_context, request)
            .await?;
        let mut task = self.task(TaskType::Tool, request);
        if let Some(ctx) = ctx {
            task.ctx = ctx;
        }
        Ok(task)
    }

    fn history_task(&mut self) -> TaskRequest {
        self.task(
            TaskType::Session,
            SessionRequest::Query {
                agent_id: self.template.agent.name.clone(),
                user_id: self.session.user_id(),
                session_id: self.template.agent.session_id.clone(),
                limit: None,
                offset: None,
            },
        )
    }

    fn memory_task(&mut self) -> TaskRequest {
        self.task(
            TaskType::Memory,
            UserMemoryRequest::Query {
                user_id: self.session.user_id(),
            },
        )
    }

    fn model_request(&self) -> anyhow::Result<CreateChatCompletionRequest> {
        let mut messages = self.messages.clone();
        let mut tools = self.template.tool_definitions.clone();
        if let Some(planning) = &self.planning {
            append_planning_prompt(&mut messages, planning)?;
            if planning.can_create_document() {
                tools.push(PlanningTurn::definition());
            }
        }
        Ok(CreateChatCompletionRequest {
            model: self.template.model.model.clone(),
            messages,
            stream: Some(true),
            max_completion_tokens: self.template.model.max_completion_tokens,
            temperature: self.template.model.temperature,
            tools: (!tools.is_empty()).then_some(tools),
            safety_identifier: Some(self.template.agent.user_id.clone()),
            ..Default::default()
        })
    }

    async fn next_model_task(&mut self) -> anyhow::Result<TaskRequest> {
        self.apply_execution_inputs().await?;
        anyhow::ensure!(
            !self.ctx.state().current().is_terminal(),
            "input context finished"
        );

        let request = self.model_request()?;
        let estimated_tokens = estimated_tokens(&request);
        if estimated_tokens > self.template.model.trigger_compression_size
            && !self
                .planning
                .as_ref()
                .is_some_and(|planning| planning.explicit)
        {
            let request = self
                .template
                .hook
                .on_compression(&self.hook_context(None), request)
                .await?;
            self.emit(
                COMPRESSION_TASK_TYPE,
                SessionEventData::CompressionStarted {
                    estimated_tokens,
                    trigger_compression_size: self.template.model.trigger_compression_size,
                },
            )
            .await?;
            let content = serde_json::to_string(
                &request
                    .messages
                    .iter()
                    .filter(|message| !matches!(message, ChatCompletionRequestMessage::System(_)))
                    .collect::<Vec<_>>(),
            )?;
            self.stage = SingleAgentStage::Compression;
            return Ok(self.task(
                TaskType::Any(COMPRESSION_TASK_TYPE.to_string()),
                WorkflowActionRequest {
                    action: "compression".to_string(),
                    payload: serde_json::json!({
                        "text": content,
                        "model": self.template.model.model,
                    }),
                },
            ));
        }

        let request = self
            .template
            .hook
            .on_model_req(&self.hook_context(None), request)
            .await?;
        self.stage = SingleAgentStage::Model;
        self.response_id = wd_tools::uuid::v4();
        self.emit(
            self.template.model.model.clone(),
            SessionEventData::ModelResponseStarted {
                response_id: self.response_id.clone(),
            },
        )
        .await?;
        Ok(self.task(TaskType::Model, request))
    }

    async fn apply_compression(&mut self, content: String) -> anyhow::Result<TaskRequest> {
        anyhow::ensure!(
            !content.trim().is_empty(),
            "compression runtime returned empty content"
        );
        let content = content.trim().to_string();
        self.emit(
            COMPRESSION_TASK_TYPE,
            SessionEventData::CompressionCompleted {
                content: content.clone(),
            },
        )
        .await?;
        self.messages
            .retain(|message| matches!(message, ChatCompletionRequestMessage::System(_)));
        self.messages.push(summary_chat_message(&content));
        self.unsaved_messages.push(SessionMessage::summary(content));

        let request = self.model_request()?;
        anyhow::ensure!(
            estimated_tokens(&request) <= self.template.model.trigger_compression_size,
            "compressed model request still exceeds trigger_compression_size ({})",
            self.template.model.trigger_compression_size
        );
        self.next_model_task().await
    }

    async fn save_task(&mut self) -> anyhow::Result<TaskRequest> {
        let messages = self
            .template
            .hook
            .on_save(&self.hook_context(None), self.unsaved_messages.clone())
            .await?;
        Ok(self.task(
            TaskType::Session,
            SessionRequest::Add {
                agent_id: self.template.agent.name.clone(),
                user_id: self.session.user_id(),
                session_id: self.template.agent.session_id.clone(),
                messages,
            },
        ))
    }

    async fn apply_execution_inputs(&mut self) -> anyhow::Result<usize> {
        let Some(binding) = self.ctx.scope().ok().and_then(|s| s.execution.clone()) else {
            return Ok(0);
        };
        // Delegated agents cannot consume the top-level Agent's steer mailbox.
        if binding.parent_invocation_id.is_some() || !self.persist_session {
            return Ok(0);
        }
        let inputs = binding.session.take_inputs(&binding.execution_id)?;
        let count = inputs.len();
        for input in inputs {
            let result = async {
                let mut text = String::new();
                let mut images = Vec::new();
                for block in input.content {
                    match block {
                        crate::protocol::ContentBlock::Text { text: part } => text.push_str(&part),
                        crate::protocol::ContentBlock::Resource { resource }
                            if resource.media_type.starts_with("image/") =>
                        {
                            images.push(
                                resource
                                    .uri
                                    .strip_prefix("file://")
                                    .unwrap_or(&resource.uri)
                                    .to_string(),
                            )
                        }
                        _ => anyhow::bail!("Agent input requires text or image resources"),
                    }
                }
                self.append_user_inputs(vec![AgentInput {
                    text,
                    images: Some(images),
                }])
                .await
            }
            .await;
            binding.session.report(
                &binding.execution_id,
                crate::ExecutionReport::InputProcessed {
                    request_id: input.request_id,
                    applied: result.is_ok(),
                    reason: result.as_ref().err().map(ToString::to_string),
                },
            )?;
            result?;
            if matches!(
                &*self.ctx.state().current(),
                crate::ContextState::Succeeded { .. }
            ) {
                break;
            }
        }
        Ok(count)
    }

    async fn append_user_inputs(&mut self, inputs: Vec<AgentInput>) -> anyhow::Result<()> {
        for mut input in inputs {
            let images = input.images.unwrap_or_default();
            input.text = self
                .template
                .hook
                .on_query(&self.hook_context(None), input.text)
                .await?;
            if matches!(
                &*self.ctx.state().current(),
                crate::ContextState::Succeeded { .. }
            ) {
                self.finish_on_drop = true;
                return Ok(());
            }
            anyhow::ensure!(
                !self.ctx.state().current().is_terminal(),
                "input context finished"
            );
            anyhow::ensure!(
                !input.text.trim().is_empty() || !images.is_empty(),
                "query is empty and has no input attachments"
            );
            let content =
                user_message_content(&input.text, &images, &self.template.model.image_detail)
                    .await?;
            self.emit(
                self.template.agent.user_id.clone(),
                SessionEventData::UserInput {
                    content: input.text.clone(),
                },
            )
            .await?;
            self.messages.push(ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content,
                    ..Default::default()
                },
            ));
            self.unsaved_messages
                .push(SessionMessage::user_with_images(input.text, images));
        }
        Ok(())
    }

    async fn prepare_messages(
        &mut self,
        history: Vec<SessionMessage>,
        task_id: Option<&str>,
    ) -> anyhow::Result<()> {
        self.messages.clear();
        let history_limit = self.template.model.history_turns.saturating_mul(2);
        let history_start = history.len().saturating_sub(history_limit);
        let summary_start = history
            .iter()
            .rposition(|message| message.role == SessionMessageRole::Summary)
            .unwrap_or(0);
        let start = history_start.max(summary_start);
        let mut prompt = self.template.prompt.clone();
        if let Some(runtime) = &self.template.runtime_context {
            let environment =
                runtime_environment(&self.ctx, &self.template, history.len() - start, start).await;
            append_prompt_section(
                &mut prompt,
                "runtime",
                priority::RUNTIME,
                runtime.to_prompt_with_environment(environment)?,
            )?;
        }
        let prompt = prompt_with_user_memory(&prompt, &self.user_memory)?;
        let prompt = self
            .template
            .hook
            .on_prompt(&self.hook_context(task_id), prompt)
            .await?;
        if !prompt.is_empty() {
            self.messages.push(ChatCompletionRequestMessage::System(
                ChatCompletionRequestSystemMessage {
                    content: prompt.into(),
                    ..Default::default()
                },
            ));
        }
        for message in &history[start..] {
            self.messages
                .push(session_message_to_chat(message, &self.template.model.image_detail).await?);
        }
        for message in &self.additional_history {
            self.messages
                .push(session_message_to_chat(message, &self.template.model.image_detail).await?);
        }
        self.messages.push(ChatCompletionRequestMessage::User(
            ChatCompletionRequestUserMessage {
                content: user_message_content(
                    &self.input,
                    &self.images,
                    &self.template.model.image_detail,
                )
                .await?,
                ..Default::default()
            },
        ));
        Ok(())
    }
}

mod lifecycle;
mod response;
mod tool_call;

use tool_call::ToolCallAccumulator;

#[cfg(test)]
include!("tests.rs");
