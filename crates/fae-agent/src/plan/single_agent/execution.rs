use super::*;

#[derive(Debug, Clone)]
pub(in crate::plan) struct SingleAgentTemplate {
    pub(in crate::plan) agent: SingleAgentInfo,
    pub(in crate::plan) prompt: String,
    pub(in crate::plan) runtime_context: Option<SingleAgentRuntimeContext>,
    pub(in crate::plan) runtime: Option<RT>,
    pub(in crate::plan) execution_mode: &'static str,
    pub(in crate::plan) model: SingleAgentModelConfig,
    pub(in crate::plan) compression: Option<SingleAgentCompressionConfig>,
    pub(in crate::plan) tool_definitions: Vec<ChatCompletionTools>,
    pub(in crate::plan) tool_routes: HashMap<String, CallableRoute>,
    pub(in crate::plan) ancestor_agents: Vec<String>,
    pub(in crate::plan) sub_agent_mode: SubAgentMode,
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
    SaveCallbacks,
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
    message_origins: HashMap<usize, Origin>,
    protected_inputs: Vec<(Origin, ChatCompletionRequestMessage)>,
    compression_run: Option<compression::CompressionRun>,
    compression_recovery: bool,
    additional_history: Vec<SessionMessage>,
    unsaved_messages: Vec<SessionMessage>,
    callback_continuation: bool,
    session_callbacks: Vec<crate::SessionCallback>,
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
        let callback_continuation = ctx.scope().ok().is_some_and(|scope| {
            scope.execution_origin.as_deref() == Some("session_callback")
                && scope
                    .execution
                    .as_ref()
                    .is_some_and(|binding| binding.parent_invocation_id.is_none())
        });
        Self {
            id: format!("single_agent-{}", wd_tools::uuid::v4()),
            ctx,
            template,
            planning: None,
            input,
            // Ephemeral plans contain orchestrator prompts, not a new user input.
            query_prepared: !persist_session || callback_continuation,
            images,
            turn_id,
            session,
            stage: SingleAgentStage::Memory,
            user_memory: Vec::new(),
            messages: Vec::new(),
            message_origins: HashMap::new(),
            protected_inputs: Vec::new(),
            compression_run: None,
            compression_recovery: false,
            additional_history,
            unsaved_messages: if callback_continuation {
                Vec::new()
            } else {
                vec![initial_message]
            },
            callback_continuation,
            session_callbacks: Vec::new(),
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
            use crate::protocol::{ContentBlock, OutputSource};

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
            let (content, output_id, source) = match &data {
                SessionEventData::ModelOutput {
                    content,
                    response_id,
                } => (
                    vec![ContentBlock::Text {
                        text: content.clone(),
                    }],
                    response_id
                        .clone()
                        .unwrap_or_else(|| self.response_id.clone()),
                    OutputSource::Model,
                ),
                SessionEventData::ModelReasoning { content } => (
                    vec![ContentBlock::Json {
                        value: serde_json::json!({"kind": "reasoning", "text": content}),
                    }],
                    self.response_id.clone(),
                    OutputSource::Model,
                ),
                SessionEventData::CompressionStarted { .. }
                | SessionEventData::CompressionCompleted { .. } => (
                    vec![ContentBlock::Json {
                        value: serde_json::to_value(&data)?,
                    }],
                    wd_tools::uuid::v4(),
                    OutputSource::Runtime,
                ),
                SessionEventData::ToolCall { call_id, .. }
                | SessionEventData::ToolOutput { call_id, .. } => {
                    let mut value = serde_json::to_value(&data)?;
                    if let Some(task_id) = task_id {
                        value["data"]["task_id"] = serde_json::Value::String(task_id.into());
                    }
                    (
                        vec![ContentBlock::Json { value }],
                        call_id.clone(),
                        OutputSource::Tool {
                            tool_name: Some(source),
                        },
                    )
                }
                _ => return Ok(()),
            };
            binding.session.report(
                &binding.execution_id,
                crate::ExecutionReport::Output {
                    invocation_id: output_binding.invocation_id,
                    output_id,
                    source,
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
        self.model_request_with(self.messages.clone())
    }

    fn model_request_with(
        &self,
        mut messages: Vec<ChatCompletionRequestMessage>,
    ) -> anyhow::Result<CreateChatCompletionRequest> {
        let mut tools = self.template.tool_definitions.clone();
        self.add_callback_prompt(&mut messages)?;
        if let Some(planning) = &self.planning {
            append_planning_prompt(
                &mut messages,
                planning.explicit,
                planning.document(),
                planning.filename_suffix(),
            )?;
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

    async fn send_model_task(
        &mut self,
        request: CreateChatCompletionRequest,
    ) -> anyhow::Result<TaskRequest> {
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

    fn push_with_origin(&mut self, message: ChatCompletionRequestMessage, origin: Origin) {
        self.message_origins.insert(self.messages.len(), origin);
        self.messages.push(message);
    }

    fn push_protected_input(&mut self, message: ChatCompletionRequestMessage, origin: Origin) {
        self.protected_inputs.push((origin, message.clone()));
        self.push_with_origin(message, origin);
    }

    async fn save_task(&mut self) -> anyhow::Result<TaskRequest> {
        self.save_with_callbacks(&[]).await
    }

    async fn save_with_callbacks(
        &mut self,
        callbacks: &[crate::SessionCallback],
    ) -> anyhow::Result<TaskRequest> {
        let mut messages = self
            .template
            .hook
            .on_save(&self.hook_context(None), self.unsaved_messages.clone())
            .await?;
        for callback in callbacks
            .iter()
            .filter(|callback| callback.outcome.is_some())
        {
            messages.push(SessionMessage::sub_agent(callback)?);
        }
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
            self.push_protected_input(
                ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                    content,
                    ..Default::default()
                }),
                Origin::CurrentUser,
            );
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
        self.messages = chat_input::baseline(
            &self.ctx,
            &self.template,
            &history,
            &self.user_memory,
            false,
            async |prompt| {
                self.template
                    .hook
                    .on_prompt(&self.hook_context(task_id), prompt)
                    .await
            },
        )
        .await?;
        let start = chat_input::history_start(&self.template, &history);
        let offset = self.messages.len() - (history.len() - start);
        for (index, message) in history[start..].iter().enumerate() {
            self.message_origins
                .insert(index + offset, Origin::from_history(&message.role));
        }
        for message in &self.additional_history {
            let chat = session_message_to_chat(message, &self.template.model.image_detail).await?;
            self.message_origins
                .insert(self.messages.len(), Origin::from_history(&message.role));
            self.messages.push(chat);
        }
        if self.callback_continuation {
            return Ok(());
        }
        self.push_protected_input(
            ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                content: user_message_content(
                    &self.input,
                    &self.images,
                    &self.template.model.image_detail,
                )
                .await?,
                ..Default::default()
            }),
            if self.persist_session {
                Origin::CurrentUser
            } else {
                Origin::TaskInput
            },
        );
        Ok(())
    }
}

mod callbacks;
pub(super) mod compression;
use compression::Origin;
mod lifecycle;
mod response;
mod tool_call;

use tool_call::ToolCallAccumulator;

#[cfg(test)]
include!("tests.rs");
