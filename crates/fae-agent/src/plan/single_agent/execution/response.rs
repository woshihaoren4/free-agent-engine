use super::*;

impl SingleAgentPlan {
    async fn consume_model(
        &mut self,
        response: ModelResponse,
    ) -> anyhow::Result<(
        String,
        Vec<ChatCompletionMessageToolCalls>,
        Option<FinishReason>,
    )> {
        match response {
            ModelResponse::Completed(response) => {
                let choice = response
                    .choices
                    .into_iter()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("model returned no choices"))?;
                let finish_reason = choice.finish_reason;
                let content = choice.message.content.unwrap_or_default();
                if !content.is_empty() {
                    self.emit(
                        self.template.model.model.clone(),
                        SessionEventData::ModelOutput {
                            response_id: Some(self.response_id.clone()),
                            content: content.clone(),
                        },
                    )
                    .await?;
                }
                Ok((
                    content,
                    choice.message.tool_calls.unwrap_or_default(),
                    finish_reason,
                ))
            }
            ModelResponse::Streaming(mut stream) => {
                let mut content = String::new();
                let mut tool_calls = BTreeMap::<u32, ToolCallAccumulator>::new();
                let mut finish_reason = None;
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk?;
                    for choice in chunk.choices {
                        if choice.finish_reason.is_some() {
                            finish_reason = choice.finish_reason;
                        }
                        if let Some(reasoning) = choice
                            .delta
                            .reasoning_content
                            .filter(|reasoning| !reasoning.is_empty())
                        {
                            self.emit(
                                self.template.model.model.clone(),
                                SessionEventData::ModelReasoning { content: reasoning },
                            )
                            .await?;
                        }
                        if let Some(delta) = choice.delta.content.filter(|delta| !delta.is_empty())
                        {
                            content.push_str(&delta);
                            self.emit(
                                self.template.model.model.clone(),
                                SessionEventData::ModelOutput {
                                    content: delta,
                                    response_id: Some(self.response_id.clone()),
                                },
                            )
                            .await?;
                        }
                        for call in choice.delta.tool_calls.unwrap_or_default() {
                            tool_calls.entry(call.index).or_default().merge(call);
                        }
                    }
                }
                let tool_calls = tool_calls
                    .into_values()
                    .map(ToolCallAccumulator::finish)
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok((content, tool_calls, finish_reason))
            }
        }
    }

    pub(super) async fn handle_model_response(
        &mut self,
        response: ModelResponse,
    ) -> anyhow::Result<PlanNext> {
        let response_id = self.response_id.clone();
        let consumed = self.consume_model(response).await;
        let (content, tool_calls, finish_reason) = match consumed {
            Ok(value) => value,
            Err(error) => {
                self.emit(
                    self.template.model.model.clone(),
                    SessionEventData::ModelResponseEnded {
                        response_id,
                        disposition: crate::session::ModelResponseDisposition::Failed,
                    },
                )
                .await?;
                self.response_id.clear();
                return Err(error);
            }
        };
        let disposition = if matches!(
            finish_reason,
            Some(FinishReason::Length | FinishReason::ContentFilter | FinishReason::FunctionCall)
        ) {
            crate::session::ModelResponseDisposition::Failed
        } else if !tool_calls.is_empty() {
            crate::session::ModelResponseDisposition::ToolCalls
        } else if content.trim().is_empty() {
            crate::session::ModelResponseDisposition::Discarded
        } else if !self.persist_session {
            crate::session::ModelResponseDisposition::Continue
        } else {
            crate::session::ModelResponseDisposition::Final
        };
        self.emit(
            self.template.model.model.clone(),
            SessionEventData::ModelResponseEnded {
                response_id,
                disposition,
            },
        )
        .await?;
        self.response_id.clear();
        if self.compression_recovery {
            anyhow::ensure!(
                tool_calls.is_empty()
                    && !content.trim().is_empty()
                    && matches!(finish_reason, Some(FinishReason::Stop) | None),
                "model did not produce a complete context recovery answer"
            );
        }
        match finish_reason {
            Some(FinishReason::Length) => anyhow::bail!(
                "model output reached max_completion_tokens before producing a complete answer; \
                 increase model.max_completion_tokens or reduce the request context"
            ),
            Some(FinishReason::ContentFilter) => {
                anyhow::bail!("model output was blocked by the content filter")
            }
            Some(FinishReason::FunctionCall) => {
                anyhow::bail!("legacy model function calls are not supported")
            }
            Some(FinishReason::ToolCalls) if tool_calls.is_empty() => {}
            Some(FinishReason::Stop | FinishReason::ToolCalls) | None => {}
        }

        if tool_calls.is_empty() {
            if content.trim().is_empty() {
                if self.empty_model_retries < MAX_EMPTY_MODEL_RETRIES {
                    self.empty_model_retries += 1;
                    self.push_with_origin(
                        ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                            content: EMPTY_MODEL_RETRY_PROMPT.into(),
                            ..Default::default()
                        }),
                        Origin::Retry,
                    );
                    return Ok(PlanNext::Tasks(vec![self.next_model_task().await?]));
                }
                anyhow::bail!(
                    "model completed without assistant output after {} retry \
                     (finish_reason: {:?})",
                    self.empty_model_retries,
                    finish_reason
                );
            }
            self.empty_model_retries = 0;
            self.final_output = content.clone();
            self.messages.push(ChatCompletionRequestMessage::Assistant(
                ChatCompletionRequestAssistantMessage {
                    content: Some(content.clone().into()),
                    ..Default::default()
                },
            ));
            self.unsaved_messages
                .push(SessionMessage::assistant(content));

            let applied = if self.compression_recovery {
                0
            } else {
                self.apply_execution_inputs().await?
            };
            if matches!(
                &*self.ctx.state().current(),
                crate::ContextState::Succeeded { .. }
            ) {
                self.finish_on_drop = true;
                return Ok(PlanNext::End);
            }
            if applied > 0 {
                return Ok(PlanNext::Tasks(vec![self.next_model_task().await?]));
            }

            if self.persist_session {
                self.stage = SingleAgentStage::Save;
                return Ok(PlanNext::Tasks(vec![self.save_task().await?]));
            }

            let callbacks = self.claim_callbacks(true)?;
            if !callbacks.is_empty() {
                return Ok(PlanNext::Tasks(vec![
                    self.prepare_callbacks(callbacks).await?,
                ]));
            }
            self.finish_on_drop = true;
            self.ctx
                .submit_result(Value::String(self.final_output.clone()))?;
            self.emit(
                self.template.agent.name.clone(),
                SessionEventData::Completed {
                    content: self.final_output.clone(),
                },
            )
            .await?;
            return Ok(PlanNext::End);
        }

        self.empty_model_retries = 0;
        self.tool_iterations += 1;
        anyhow::ensure!(
            self.tool_iterations <= self.template.model.max_tool_iterations,
            "model exceeded max_tool_iterations ({})",
            self.template.model.max_tool_iterations
        );

        let assistant_message = ChatCompletionRequestAssistantMessage {
            content: (!content.is_empty())
                .then_some(ChatCompletionRequestAssistantMessageContent::Text(content)),
            tool_calls: Some(tool_calls.clone()),
            ..Default::default()
        };
        self.messages
            .push(ChatCompletionRequestMessage::Assistant(assistant_message));

        let mut tasks = Vec::with_capacity(tool_calls.len());
        let mut available_tools = self
            .template
            .tool_routes
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        if self
            .planning
            .as_ref()
            .is_some_and(PlanningTurn::can_create_document)
        {
            available_tools.push(PLAN_TOOL_NAME.into());
        }
        available_tools.sort();
        for call in tool_calls {
            let ChatCompletionMessageToolCalls::Function(call) = call else {
                anyhow::bail!("custom tool calls are not supported");
            };
            let call_id = call.id;
            let tool_name = call.function.name;
            let arguments = call.function.arguments;
            let enters_todo_mode = self.terminal_tool_completion.is_none()
                && tool_name == TODO_TOOL_NAME
                && serde_json::from_str::<serde_json::Value>(&arguments)
                    .ok()
                    .and_then(|arguments| {
                        arguments
                            .get("operation")
                            .and_then(serde_json::Value::as_str)
                            .map(|operation| operation == "create")
                    })
                    .unwrap_or(false);
            if !matches!(
                self.template.tool_routes.get(&tool_name),
                Some(CallableRoute::Agent { .. } | CallableRoute::Session { .. })
            ) {
                self.emit(
                    tool_name.clone(),
                    SessionEventData::ToolCall {
                        call_id: call_id.clone(),
                        arguments: arguments.clone(),
                    },
                )
                .await?;
            }
            if let Some(planning) = self
                .planning
                .as_mut()
                .filter(|planning| tool_name == PLAN_TOOL_NAME && planning.can_create_document())
            {
                let output = match planning.create_document(&arguments).await {
                    Ok(value) => value,
                    Err(error) => serde_json::json!({
                        "error": {"type": "planning_tool_failed", "message": format!("{error:#}")}
                    }),
                }
                .to_string();
                self.emit(
                    tool_name,
                    SessionEventData::ToolOutput {
                        call_id: call_id.clone(),
                        output: output.clone(),
                        completed: true,
                    },
                )
                .await?;
                self.messages.push(ChatCompletionRequestMessage::Tool(
                    ChatCompletionRequestToolMessage {
                        content: ChatCompletionRequestToolMessageContent::Text(output),
                        tool_call_id: call_id,
                    },
                ));
                continue;
            }
            let Some(route) = self.template.tool_routes.get(&tool_name).cloned() else {
                let output = serde_json::json!({
                    "error": {
                        "type": "unavailable_tool",
                        "message": format!(
                            "Tool `{tool_name}` is unavailable. Call one of the available tools \
                             using its exact name."
                        ),
                        "requested_tool": tool_name,
                        "available_tools": available_tools,
                    }
                })
                .to_string();
                self.emit(
                    tool_name,
                    SessionEventData::ToolOutput {
                        call_id: call_id.clone(),
                        output: output.clone(),
                        completed: true,
                    },
                )
                .await?;
                self.messages.push(ChatCompletionRequestMessage::Tool(
                    ChatCompletionRequestToolMessage {
                        content: ChatCompletionRequestToolMessageContent::Text(output),
                        tool_call_id: call_id,
                    },
                ));
                continue;
            };
            let routed = match route {
                CallableRoute::Tool(runtime_tool_name) => {
                    if enters_todo_mode && self.todo_ctx.is_none() {
                        self.todo_ctx = Some(
                            self.ctx
                                .with_todo_plan(self.id.clone(), self.input.clone())?,
                        );
                    }
                    let todo_ctx = (tool_name == TODO_TOOL_NAME)
                        .then(|| self.todo_ctx.clone())
                        .flatten();
                    let request = ToolRequest::new(runtime_tool_name, arguments);
                    Some((
                        self.tool_task_with_context(request, todo_ctx).await?,
                        PendingCallKind::Tool,
                    ))
                }
                CallableRoute::Mcp { server, tool_name } => Some((
                    self.task(TaskType::Mcp, McpRequest::new(server, tool_name, arguments)),
                    PendingCallKind::Mcp,
                )),
                CallableRoute::Agent { sources } | CallableRoute::Session { sources } => {
                    let args = serde_json::from_str::<Value>(&arguments).unwrap_or_default();
                    let delegate = args["agent_id"].as_str().and_then(|agent_id| {
                        sources.get(agent_id).cloned().map(|source| {
                            AgentToolInvocation::for_sub_agent(
                                agent_id.to_string(),
                                source,
                                self.template.agent.name.clone(),
                                self.template.ancestor_agents.clone(),
                            )
                        })
                    });
                    let task = self
                        .tool_task(
                            ToolRequest::new(tool_name.clone(), arguments.clone()).with_invocation(
                                ToolInvocation::Session(SessionToolInvocation {
                                    caller_agent_id: self.template.agent.name.clone(),
                                    ancestors: self.template.ancestor_agents.clone(),
                                    mode: self.template.sub_agent_mode,
                                    call_id: call_id.clone(),
                                    delegate,
                                }),
                            ),
                        )
                        .await?;
                    self.emit_with_task(
                        tool_name.clone(),
                        SessionEventData::ToolCall {
                            call_id: call_id.clone(),
                            arguments,
                        },
                        Some(&task.meta.id),
                    )
                    .await?;
                    Some((task, PendingCallKind::Tool))
                }
                CallableRoute::Workflow { workflow_ids } => {
                    let call: WorkflowCall = serde_json::from_str(&arguments).map_err(|error| {
                        anyhow::anyhow!("invalid `{WORKFLOW_TOOL_NAME}` arguments: {error}")
                    })?;
                    anyhow::ensure!(
                        workflow_ids.contains(&call.workflow_id),
                        "workflow `{}` is not configured",
                        call.workflow_id
                    );
                    Some((
                        self.tool_task(ToolRequest::new(WORKFLOW_TOOL_NAME.to_string(), arguments))
                            .await?,
                        PendingCallKind::Tool,
                    ))
                }
                CallableRoute::Orchestrated { message } => {
                    self.emit(
                        tool_name.clone(),
                        SessionEventData::ToolOutput {
                            call_id: call_id.clone(),
                            output: message.clone(),
                            completed: true,
                        },
                    )
                    .await?;
                    self.messages.push(ChatCompletionRequestMessage::Tool(
                        ChatCompletionRequestToolMessage {
                            content: ChatCompletionRequestToolMessageContent::Text(message),
                            tool_call_id: call_id.clone(),
                        },
                    ));
                    None
                }
            };
            let Some((task, kind)) = routed else {
                continue;
            };
            self.pending_tools.insert(
                task.meta.id.clone(),
                PendingCall {
                    call_id,
                    tool_name,
                    kind,
                    enters_todo_mode,
                },
            );
            tasks.push(task);
        }
        if tasks.is_empty() {
            return Ok(PlanNext::Tasks(vec![self.next_model_task().await?]));
        }
        self.stage = SingleAgentStage::Tools {
            remaining: tasks.len(),
        };
        Ok(PlanNext::Tasks(tasks))
    }

    pub(super) async fn handle_tool_response(
        &mut self,
        task_id: String,
        response: ToolResponse,
    ) -> anyhow::Result<PlanNext> {
        let mut response = self
            .template
            .hook
            .on_tools_resp(&self.hook_context(Some(&task_id)), response)
            .await?;
        let pending = self
            .pending_tools
            .remove(&task_id)
            .ok_or_else(|| anyhow::anyhow!("unknown tool task `{task_id}`"))?;

        let completed_output = loop {
            match response.next().await? {
                ToolRespItem::Streaming(output) => {
                    self.emit(
                        pending.tool_name.clone(),
                        SessionEventData::ToolOutput {
                            call_id: pending.call_id.clone(),
                            output,
                            completed: false,
                        },
                    )
                    .await?;
                }
                ToolRespItem::Completed(output) => {
                    self.emit(
                        pending.tool_name.clone(),
                        SessionEventData::ToolOutput {
                            call_id: pending.call_id.clone(),
                            output: output.clone(),
                            completed: true,
                        },
                    )
                    .await?;
                    break output;
                }
            }
        };

        self.finish_tool_call(pending, completed_output).await
    }

    pub(super) async fn handle_mcp_response(
        &mut self,
        task_id: String,
        response: McpResponse,
    ) -> anyhow::Result<PlanNext> {
        let pending = self
            .pending_tools
            .remove(&task_id)
            .ok_or_else(|| anyhow::anyhow!("unknown MCP task `{task_id}`"))?;
        self.emit(
            pending.tool_name.clone(),
            SessionEventData::ToolOutput {
                call_id: pending.call_id.clone(),
                output: response.output.clone(),
                completed: true,
            },
        )
        .await?;
        self.finish_tool_call(pending, response.output).await
    }

    async fn finish_tool_call(
        &mut self,
        pending: PendingCall,
        output: String,
    ) -> anyhow::Result<PlanNext> {
        if pending.enters_todo_mode {
            let result: serde_json::Value = serde_json::from_str(&output)?;
            if result.get("code").is_none() {
                anyhow::ensure!(
                    self.pending_todo_output.is_none(),
                    "todo create was called more than once in one agent step"
                );
                self.pending_todo_output = Some(output.clone());
            }
        }
        let terminal_output = self
            .terminal_tool_completion
            .as_ref()
            .filter(|terminal| terminal.tool_name == pending.tool_name)
            .map(|terminal| (terminal.output_formatter)(&output))
            .transpose()?;
        self.messages.push(ChatCompletionRequestMessage::Tool(
            ChatCompletionRequestToolMessage {
                content: ChatCompletionRequestToolMessageContent::Text(output),
                tool_call_id: pending.call_id,
            },
        ));

        let all_tools_completed = {
            let SingleAgentStage::Tools { remaining } = &mut self.stage else {
                anyhow::bail!("received tool response outside tool stage");
            };
            *remaining -= 1;
            *remaining == 0
        };
        if let Some(content) = terminal_output {
            anyhow::ensure!(
                self.pending_terminal_output.is_none(),
                "terminal tool was called more than once in one agent step"
            );
            self.pending_terminal_output = Some(content);
        }
        if !all_tools_completed {
            return Ok(PlanNext::Tasks(Vec::new()));
        }

        if let Some(content) = self.pending_terminal_output.take() {
            self.terminal_tool_completion = None;
            self.final_output = content.clone();
            self.finish_on_drop = true;
            self.ctx.submit_result(Value::String(content.clone()))?;
            self.emit(
                self.template.agent.name.clone(),
                SessionEventData::Completed { content },
            )
            .await?;
            return Ok(PlanNext::End);
        }
        if let Some(output) = self.pending_todo_output.take() {
            let (todo_plan, next) = SingleAgentTodoPlan::resume_from_created_todos(
                self.ctx.clone(),
                self.template.clone(),
                self.input.clone(),
                self.images.clone(),
                self.turn_id,
                self.session.clone(),
                self.todo_ctx
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("todo creation has no plan context"))?,
                output,
            )
            .await?;
            self.owns_active_turn = false;
            self.todo_plan = Some(Box::new(todo_plan));
            return Ok(next);
        }
        Ok(PlanNext::Tasks(vec![self.next_model_task().await?]))
    }
}
