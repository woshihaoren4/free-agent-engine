use super::*;

#[derive(Clone)]
pub struct SingleAgentPlanBuilder {
    home_dir: PathBuf,
    hooks: Vec<Arc<dyn SingleAgentHookBuilder>>,
    timer_workspace: Option<PathBuf>,
}

impl std::fmt::Debug for SingleAgentPlanBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleAgentPlanBuilder")
            .field("home_dir", &self.home_dir)
            .field("hook_count", &self.hooks.len())
            .finish()
    }
}

impl Default for SingleAgentPlanBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SingleAgentPlanBuilder {
    pub fn new() -> Self {
        Self::with_home_dir(default_fae_home())
    }

    pub fn with_home_dir(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: home_dir.into(),
            hooks: Vec::new(),
            timer_workspace: None,
        }
    }

    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    /// Trusted host execution environment; never populated from model arguments.
    pub fn set_timer_workspace(&mut self, workspace: PathBuf) {
        self.set_workspace(workspace);
    }

    /// Bind the default directory without changing the service process directory.
    pub fn set_workspace(&mut self, workspace: PathBuf) {
        self.timer_workspace = Some(absolute_path(&workspace));
    }

    pub fn hooks(&self) -> &[Arc<dyn SingleAgentHookBuilder>] {
        &self.hooks
    }

    pub fn add_hook<H>(&mut self, builder: H)
    where
        H: SingleAgentHookBuilder,
    {
        self.hooks.push(Arc::new(builder));
    }

    pub fn add_hook_arc(&mut self, builder: Arc<dyn SingleAgentHookBuilder>) {
        self.hooks.push(builder);
    }

    pub fn remove_hooks(&mut self) -> Vec<Arc<dyn SingleAgentHookBuilder>> {
        std::mem::take(&mut self.hooks)
    }

    pub async fn load_config(
        &self,
        source: &SingleAgentSource,
    ) -> anyhow::Result<(SingleAgentConfig, String)> {
        let (config_path, prompt_path, expected_agent_id) = self.source_paths(source)?;

        let config_bytes = tokio::fs::read(&config_path).await.map_err(|error| {
            anyhow::anyhow!(
                "load single-agent config `{}`: {error}",
                config_path.display()
            )
        })?;
        let config: SingleAgentConfig = serde_json::from_slice(&config_bytes).map_err(|error| {
            anyhow::anyhow!(
                "parse single-agent config `{}`: {error}",
                config_path.display()
            )
        })?;
        validate_config(&config)?;
        if let Some(agent_id) = expected_agent_id {
            anyhow::ensure!(
                config.agent.name == agent_id,
                "agent config `{}` contains name `{}`, expected `{agent_id}`",
                config_path.display(),
                config.agent.name
            );
        }
        let prompt = tokio::fs::read_to_string(&prompt_path)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "load single-agent prompt `{}`: {error}",
                    prompt_path.display()
                )
            })?;
        Ok((config, prompt))
    }

    async fn load_execution_config(
        &self,
        ctx: &Ctx,
        source: &SingleAgentSource,
    ) -> anyhow::Result<(SingleAgentConfig, String)> {
        let agent_id = match source {
            SingleAgentSource::AgentId(id) => id.clone(),
            SingleAgentSource::Paths { .. } => ctx.scope()?.agent_id.clone().ok_or_else(|| {
                anyhow::anyhow!("file definition requires a resolved Agent identity")
            })?,
        };
        let reference = serde_json::to_string(source)?;
        ctx.definition(
            format!("agent:{reference}"),
            crate::PlanTarget::Agent { agent_id },
            Some(reference),
            self.load_config(source),
        )
        .await
    }

    fn source_paths<'a>(
        &self,
        source: &'a SingleAgentSource,
    ) -> anyhow::Result<(PathBuf, PathBuf, Option<&'a str>)> {
        Ok(match source {
            SingleAgentSource::AgentId(agent_id) => {
                validate_agent_id(agent_id)?;
                let agents_dir = self.home_dir.join("agents");
                (
                    agents_dir.join(format!("{agent_id}_config.json")),
                    agents_dir.join(format!("{agent_id}_prompt.txt")),
                    Some(agent_id.as_str()),
                )
            }
            SingleAgentSource::Paths { config, prompt } => (config.clone(), prompt.clone(), None),
        })
    }

    pub(super) async fn build_hook(&self) -> Arc<dyn SingleAgentHook> {
        let mut hooks = Vec::with_capacity(self.hooks.len());
        for builder in &self.hooks {
            hooks.push(builder.build().await);
        }
        Arc::new(CompositeSingleAgentHook::new(hooks))
    }
}

#[async_trait::async_trait]
impl PlanBuilderWithEnv<SingleAgentEnv> for SingleAgentPlanBuilder {
    async fn prepare_child_spec(
        &self,
        ctx: &Ctx,
        env: &SingleAgentEnv,
    ) -> anyhow::Result<crate::ContextChildSpec> {
        if ctx
            .scope()
            .ok()
            .is_some_and(|scope| scope.execution.is_some())
        {
            let (config, _) = self.load_execution_config(ctx, &env.source).await?;
            return Ok(crate::ContextChildSpec {
                execution: true,
                agent_id: Some(config.agent.name),
                turn_id: Some(env.session.inner.next_turn_id.load(Ordering::Relaxed)),
                ..Default::default()
            });
        }
        self.child_spec(env).await
    }
    async fn child_spec(&self, env: &SingleAgentEnv) -> anyhow::Result<crate::ContextChildSpec> {
        let (config, _) = self.load_config(&env.source).await?;
        Ok(crate::ContextChildSpec {
            timer_source: Some(env.source.clone()),
            timer_workspace: self.timer_workspace.clone(),
            workspace: self
                .timer_workspace
                .clone()
                .or_else(|| std::env::current_dir().ok()),
            execution: true,
            session: Some(crate::ContextSession {
                session_id: env.session_id.clone().unwrap_or(config.agent.session_id),
                session: env.session.clone(),
            }),
            agent_id: Some(config.agent.name),
            turn_id: Some(env.session.inner.next_turn_id.load(Ordering::Relaxed)),
            ..Default::default()
        })
    }
    async fn build(&self, rt: RT, ctx: Ctx, env: SingleAgentEnv) -> anyhow::Result<Box<dyn Plan>> {
        anyhow::ensure!(
            !env.input.trim().is_empty()
                || !env.images.is_empty()
                || ctx.scope()?.execution_origin.as_deref() == Some("session_callback"),
            "input and images cannot both be empty"
        );
        anyhow::ensure!(!env.user_id.trim().is_empty(), "user_id cannot be empty");
        anyhow::ensure!(
            env.session.user_id() == env.user_id,
            "agent environment and session users do not match"
        );
        let mode = SingleAgentMode::parse(env.mode.as_deref())?;
        let explicit_plan = mode == Some(SingleAgentMode::Plan);
        anyhow::ensure!(
            !explicit_plan || env.planning.is_some(),
            "single-agent plan mode requires an interactive session host"
        );
        let (mut config, base_prompt) = if ctx.scope().ok().is_some_and(|s| s.execution.is_some()) {
            self.load_execution_config(&ctx, &env.source).await?
        } else {
            self.load_config(&env.source).await?
        };
        config.agent.user_id = env.user_id.clone();
        anyhow::ensure!(
            !env.ancestor_agents.contains(&config.agent.name),
            "recursive sub-agent call detected for `{}`",
            config.agent.name
        );
        let mut ancestor_agents = env.ancestor_agents;
        ancestor_agents.push(config.agent.name.clone());
        if let Some(session_id) = env.session_id {
            anyhow::ensure!(!session_id.trim().is_empty(), "session_id cannot be empty");
            config.agent.session_id = session_id;
        }
        let turn_id = env.session.inner.next_turn_id.load(Ordering::Relaxed);
        if let Ok(scope) = ctx.scope() {
            anyhow::ensure!(
                scope.user.user_id == env.user_id,
                "agent environment user does not match context user"
            );
            anyhow::ensure!(
                scope.agent_id.as_deref() == Some(&config.agent.name),
                "agent ownership does not match context"
            );
            if let Some(execution) = &scope.execution {
                let key = execution.session.key();
                anyhow::ensure!(
                    key.user_id.as_str() == env.user_id
                        && key.session_id.as_str() == config.agent.session_id,
                    "agent session does not match execution"
                );
            } else {
                anyhow::ensure!(
                    scope
                        .session
                        .as_ref()
                        .is_some_and(|s| s.session_id == config.agent.session_id
                            && s.session.same_session(&env.session)),
                    "agent session does not match context"
                );
            }
        } else {
            let mut scope = crate::ContextScope::root(env.user_id.clone());
            scope.agent_id = Some(config.agent.name.clone());
            scope.session = Some(crate::ContextSession {
                session_id: config.agent.session_id.clone(),
                session: env.session.clone(),
            });
            scope.turn_id = Some(turn_id);
            scope.workspace = self
                .timer_workspace
                .clone()
                .or_else(|| std::env::current_dir().ok());
            if let Some(workspace) = &self.timer_workspace {
                scope.timer_execution = Some(Arc::new(crate::TimerExecutionBinding {
                    owner: crate::TimerOwner {
                        agent_id: config.agent.name.clone(),
                        user_id: env.user_id.clone(),
                    },
                    source: env.source.clone(),
                    workspace: workspace.clone(),
                }));
            }
            ctx.bind_scope(scope)?;
        }
        env.session.bind_context(ctx.clone());
        let mut template = self
            .chat_template(rt, &ctx, &env.source, config, &base_prompt, mode)
            .await?;
        template.ancestor_agents = ancestor_agents;
        template.hook = if explicit_plan {
            Arc::new(CompositeSingleAgentHook::default())
        } else {
            self.build_hook().await
        };
        let turn_id = env.session.activate_turn()?;

        Ok(build_single_agent_plan(
            ctx,
            template,
            env.input,
            env.images,
            turn_id,
            env.session,
            mode,
            env.planning,
        ))
    }
}

impl SingleAgentPlanBuilder {
    /// Estimate the ordinary chat baseline without starting a turn or building custom hooks.
    pub async fn preview_chat_context(
        &self,
        rt: RT,
        ctx: &Ctx,
        source: &SingleAgentSource,
        (mut config, base_prompt): (SingleAgentConfig, String),
        session: &crate::SessionConfig,
        (history, memories): (&[SessionMessage], &[UserMemory]),
        document: Option<&PlanDocument>,
        augment_prompt: impl AsyncFnOnce(String) -> anyhow::Result<String>,
    ) -> anyhow::Result<u64> {
        config.agent.user_id = ctx.scope()?.user.user_id.clone();
        config.agent.session_id = session.session_id.to_string();
        let template = self
            .chat_template(rt, ctx, source, config, &base_prompt, None)
            .await?;
        let mut messages =
            chat_input::baseline(ctx, &template, history, memories, true, augment_prompt).await?;
        if let Some(document) = document {
            append_planning_prompt(&mut messages, false, Some(document), "")?;
        }
        message::estimated_input_tokens(messages, &template.tool_definitions)
    }

    async fn chat_template(
        &self,
        rt: RT,
        ctx: &Ctx,
        source: &SingleAgentSource,
        config: SingleAgentConfig,
        base_prompt: &str,
        mode: Option<SingleAgentMode>,
    ) -> anyhow::Result<SingleAgentTemplate> {
        let (config_path, prompt_path, _) = self.source_paths(source)?;
        let explicit_plan = mode == Some(SingleAgentMode::Plan);
        let (skills, sub_agents, workflows) = if explicit_plan {
            (vec![], vec![], vec![])
        } else {
            (
                resolve_skills(&rt, &config.skills).await?,
                self.resolve_sub_agents(ctx, &config.agent.name, &config.sub_agents)
                    .await?,
                resolve_workflows(&rt, &config.workflows).await?,
            )
        };
        let configured_tools = config
            .tools
            .iter()
            .filter(|tool_name| {
                !matches!(
                    tool_name.as_str(),
                    AGENT_TOOL_NAME | WORKFLOW_TOOL_NAME | SESSION_TOOL_NAME | "default__session"
                )
            })
            .cloned()
            .collect::<Vec<_>>();
        let (mut tool_definitions, mut tool_routes) = if explicit_plan {
            (vec![], HashMap::new())
        } else {
            resolve_tools(&rt, ctx, &configured_tools).await?
        };
        anyhow::ensure!(
            skills.is_empty()
                || tool_routes.keys().any(|name| matches!(
                    name.as_str(),
                    "read_file" | "execute_command" | "execute_python"
                )),
            "agents with skills require a configured file or command reading tool"
        );
        if mode == Some(SingleAgentMode::Todo) {
            anyhow::ensure!(
                matches!(
                    tool_routes.get(TODO_TOOL_NAME),
                    Some(CallableRoute::Tool(_))
                ),
                "single-agent todo mode requires the `todo` tool"
            );
        }
        let (mcp_definitions, mcp_routes, mcp_tools) = if explicit_plan {
            (vec![], HashMap::new(), vec![])
        } else {
            resolve_mcp_tools(&rt, ctx, &config.mcp_servers).await?
        };
        for (name, route) in mcp_routes {
            anyhow::ensure!(
                tool_routes.insert(name.clone(), route).is_none(),
                "multiple configured tools expose the model name `{name}`"
            );
        }
        tool_definitions.extend(mcp_definitions);
        if !explicit_plan
            && (!sub_agents.is_empty()
                || config
                    .tools
                    .iter()
                    .any(|name| matches!(name.as_str(), SESSION_TOOL_NAME | "default__session")))
        {
            let scope = ctx.scope()?;
            let can_manage = scope.workflow_id.is_none()
                && scope.node_id.is_none()
                && scope
                    .execution
                    .as_ref()
                    .is_none_or(|binding| binding.parent_invocation_id.is_none())
                && scope
                    .session_tools
                    .as_ref()
                    .is_none_or(|access| access.owner.id() == config.agent.name);
            let sources = sub_agents
                .iter()
                .map(|agent| (agent.agent_id.clone(), agent.source.clone()))
                .collect::<HashMap<_, _>>();
            let mut targets = sub_agents
                .iter()
                .map(|agent| agent.agent_id.clone())
                .collect::<Vec<_>>();
            if can_manage {
                targets.insert(0, config.agent.name.clone());
            }
            anyhow::ensure!(
                tool_routes
                    .insert(
                        SESSION_TOOL_NAME.to_string(),
                        CallableRoute::Session {
                            sources: sources.clone()
                        }
                    )
                    .is_none(),
                "configured tool name `{SESSION_TOOL_NAME}` conflicts with the session tool"
            );
            if !sources.is_empty() {
                anyhow::ensure!(
                    tool_routes
                        .insert(
                            AGENT_TOOL_NAME.to_string(),
                            CallableRoute::Agent { sources }
                        )
                        .is_none(),
                    "configured tool name `{AGENT_TOOL_NAME}` conflicts with the sub-agent compatibility route"
                );
            }
            tool_definitions.push(ChatCompletionTools::Function(
                async_openai::types::chat::ChatCompletionTool {
                    function: serde_json::from_value(session_tool_definition(
                        &targets, can_manage,
                    ))?,
                },
            ));
        }
        if !workflows.is_empty() {
            anyhow::ensure!(
                tool_routes
                    .insert(
                        WORKFLOW_TOOL_NAME.to_string(),
                        CallableRoute::Workflow {
                            workflow_ids: workflows
                                .iter()
                                .map(|workflow| workflow.workflow_id.clone())
                                .collect(),
                        },
                    )
                    .is_none(),
                "configured tool name `{WORKFLOW_TOOL_NAME}` conflicts with the workflow tool"
            );
            tool_definitions.push(workflow_tool_definition(&workflows));
        }
        let prompt = build_prompt(
            base_prompt,
            &config.prompt_sections,
            &skills,
            &mcp_tools,
            &sub_agents,
            &workflows,
            None,
        )?;
        let mut runtime_context = SingleAgentRuntimeContext::new(
            &config.agent,
            &self.home_dir,
            &config_path,
            &prompt_path,
        );
        runtime_context.bind_environment(ctx.scope()?.as_ref());
        Ok(SingleAgentTemplate {
            agent: config.agent,
            prompt,
            runtime_context: Some(runtime_context),
            runtime: Some(rt),
            execution_mode: "chat",
            model: config.model,
            compression: config.compression,
            tool_definitions,
            tool_routes,
            ancestor_agents: Vec::new(),
            sub_agent_mode: config.sub_agent_mode,
            hook: Arc::new(CompositeSingleAgentHook::default()),
        })
    }

    pub(super) async fn resolve_sub_agents(
        &self,
        ctx: &Ctx,
        parent_agent_name: &str,
        configs: &[SubAgentConfig],
    ) -> anyhow::Result<Vec<ResolvedSubAgent>> {
        let mut agents = Vec::with_capacity(configs.len());
        let mut seen = std::collections::HashSet::with_capacity(configs.len());
        for entry in configs {
            let agent_id = entry.id();
            validate_agent_id(agent_id)?;
            anyhow::ensure!(
                seen.insert(agent_id),
                "sub-agent `{agent_id}` is configured more than once"
            );
            let (source, desc) = match entry {
                SubAgentConfig::Local { id } => {
                    anyhow::ensure!(
                        id != parent_agent_name,
                        "agent `{parent_agent_name}` cannot mount itself as a sub-agent"
                    );
                    let source = SingleAgentSource::AgentId(id.clone());
                    let (config, _) =
                        self.load_execution_config(ctx, &source)
                            .await
                            .map_err(|error| {
                                anyhow::anyhow!(
                                    "load sub-agent `{agent_id}` configuration: {error}"
                                )
                            })?;
                    (SubAgentRoute::Local(source), config.agent.desc)
                }
                SubAgentConfig::Cloud {
                    addr,
                    token,
                    desc,
                    workspace,
                    delegation,
                    ..
                } => {
                    let mut target = CloudSubAgent::new(addr, token, workspace.as_deref())
                        .map_err(|error| {
                            anyhow::anyhow!("cloud sub-agent `{agent_id}`: {error}")
                        })?;
                    target.delegation.clone_from(delegation);
                    (SubAgentRoute::Cloud(target), desc.trim().to_owned())
                }
            };
            anyhow::ensure!(
                !desc.trim().is_empty(),
                "sub-agent `{agent_id}` description cannot be empty"
            );
            agents.push(ResolvedSubAgent {
                agent_id: agent_id.into(),
                desc,
                source,
            });
        }
        Ok(agents)
    }
}

mod config;
mod prompt;
mod tools;

pub(super) use config::*;
pub(super) use prompt::*;
pub(in crate::plan) use tools::CallableRoute;
pub use tools::session_tool_definition;
pub(super) use tools::{ResolvedSubAgent, ResolvedWorkflow, workflow_tool_definition};
