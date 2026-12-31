use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fae_agent::{
    ContextNull, Ctx, Event, EventType, RuntimeSelectExec, TaskError, TaskReq, TaskResp, TaskType,
    ToolInvocation, ToolRequest, ToolResponse, Tools, hook::tools_hook::ToolsHookBuilder,
};
use serde_json::Value;
use wd_tools::channel::{Channel, Receiver, Sender};

pub struct ToolsRuntime {
    tools: HashMap<String, Arc<dyn Tools>>,
    tools_hooks: Vec<Box<dyn ToolsHookBuilder>>,
    event_sender: Sender<Event>,
    event_receiver: Receiver<Event>,
    plugins: Option<fae_agent::plugin::adapter::PluginAdapter>,
    descriptions: Mutex<HashMap<ToolDescriptionKey, Value>>,
}

type ToolDescriptionKey = (String, Option<String>, Option<PathBuf>);

impl std::fmt::Debug for ToolsRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolsRuntime")
            .field("tools", &self.tools)
            .field("tools_hook_count", &self.tools_hooks.len())
            .field("event_sender", &self.event_sender)
            .field("event_receiver", &self.event_receiver)
            .finish()
    }
}

impl Default for ToolsRuntime {
    fn default() -> Self {
        let (event_sender, event_receiver) = Channel::new(1024);
        Self {
            tools: HashMap::new(),
            tools_hooks: Vec::new(),
            event_sender,
            event_receiver,
            plugins: None,
            descriptions: Mutex::default(),
        }
    }
}

impl ToolsRuntime {
    pub const ID: &'static str = "tools_default";

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_plugins(mut self, manager: Arc<fae_agent::plugin::PluginManager>) -> Self {
        self.plugins = Some(fae_agent::plugin::adapter::PluginAdapter::new(manager));
        self
    }

    pub fn tools(&self) -> &HashMap<String, Arc<dyn Tools>> {
        &self.tools
    }

    pub fn tool(&self, tool_name: &str) -> Option<&dyn Tools> {
        self.tools.get(tool_name).map(Arc::as_ref)
    }

    pub fn tools_hooks(&self) -> &[Box<dyn ToolsHookBuilder>] {
        &self.tools_hooks
    }

    pub fn contains_tool(&self, tool_name: &str) -> bool {
        self.tools.contains_key(tool_name)
    }

    pub fn add_tool(&mut self, tool: Box<dyn Tools>) {
        let tool: Arc<dyn Tools> = tool.into();
        let names = tool.toolsets();
        let mut unique = std::collections::HashSet::new();
        assert!(
            !names.is_empty()
                && names
                    .iter()
                    .all(|name| { !name.trim().is_empty() && unique.insert(*name) }),
            "toolsets must contain nonempty, unique tool names"
        );
        for name in names {
            self.tools.insert(name.into(), tool.clone());
        }
    }

    pub fn remove_tool(&mut self, name: &str) -> Option<Arc<dyn Tools>> {
        self.tools.remove(name)
    }

    pub fn add_tools_hook<H>(&mut self, hook: H)
    where
        H: ToolsHookBuilder,
    {
        self.tools_hooks.push(Box::new(hook));
    }

    pub fn add_tools_hook_box(&mut self, hook: Box<dyn ToolsHookBuilder>) {
        self.tools_hooks.push(hook);
    }

    pub fn remove_tools_hooks(&mut self) -> Vec<Box<dyn ToolsHookBuilder>> {
        std::mem::take(&mut self.tools_hooks)
    }

    async fn build_tool(
        &self,
        ctx: &Ctx,
        tool_name: &str,
        native_agent: bool,
    ) -> anyhow::Result<Arc<dyn Tools>> {
        // A typed sub-agent invocation already has a host-owned target.
        if !native_agent
            && let Some(plugins) = &self.plugins
            && let Some(tool) = plugins.tool(ctx, tool_name)?
        {
            return Ok(tool);
        }
        let mut tool = self
            .tools
            .get(tool_name)
            .cloned()
            .ok_or_else(|| crate::tools::unsupported_tool(tool_name))?;
        for hook in &self.tools_hooks {
            tool = hook.build(tool).await;
        }
        Ok(tool)
    }

    async fn exec_tool(
        &self,
        task: TaskReq<ToolRequest>,
    ) -> fae_agent::Result<TaskResp<ToolResponse>> {
        let TaskReq { ctx, meta, req } = task;
        let tool = self
            .build_tool(&ctx, req.get_tool_name(), req.invocation().is_some())
            .await?;
        let resp = tool.exec(&ctx, req).await?;

        Ok(TaskResp { ctx, meta, resp })
    }
}

#[async_trait::async_trait]
impl RuntimeSelectExec<ToolRequest, ToolResponse, String, Value> for ToolsRuntime {
    fn id(&self) -> &str {
        Self::ID
    }

    fn tys(&self) -> Vec<TaskType> {
        vec![TaskType::Tool]
    }

    async fn watch(&self) -> fae_agent::Result<Receiver<Event>> {
        Ok(self.event_receiver.clone())
    }

    async fn select(&self, ty: TaskType, tool_name: String) -> fae_agent::Result<Value> {
        let ctx = Ctx::new(Arc::new(ContextNull));
        self.select_with_context(&ctx, ty, tool_name).await
    }

    async fn select_with_context(
        &self,
        ctx: &Ctx,
        ty: TaskType,
        tool_name: String,
    ) -> fae_agent::Result<Value> {
        if ty != TaskType::Tool {
            return Err(fae_agent::Error::RuntimeNoSupport);
        }

        let plugin = self
            .plugins
            .as_ref()
            .map(|plugins| plugins.tool(ctx, &tool_name))
            .transpose()?
            .flatten();
        let custom = plugin.is_some() || !self.tools_hooks.is_empty();
        let scope = ctx.scope().ok();
        let key = (
            tool_name.clone(),
            scope.as_ref().and_then(|scope| scope.agent_id.clone()),
            scope.as_ref().and_then(|scope| scope.workspace.clone()),
        );
        if custom && scope.as_ref().is_some_and(|scope| scope.prompt_preview) {
            return self
                .descriptions
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!("no cached description for tool `{tool_name}`").into()
                });
        }
        let tool = match plugin {
            Some(tool) => tool,
            None => self.build_tool(ctx, &tool_name, true).await?,
        };
        let description = tool.desc(ctx, &tool_name).await?;
        if custom {
            self.descriptions
                .lock()
                .unwrap()
                .insert(key, description.clone());
        }
        Ok(description)
    }

    async fn spawn(&self, task: TaskReq<ToolRequest>) -> fae_agent::Result<()> {
        let TaskReq { ctx, mut meta, req } = task;
        let tool = self
            .build_tool(&ctx, req.get_tool_name(), req.invocation().is_some())
            .await?;
        let event_sender = self.event_sender.clone();
        let propagate_stop = match req.invocation() {
            Some(ToolInvocation::Session(_)) => true,
            Some(ToolInvocation::Agent(agent)) => agent.is_cloud(),
            None => false,
        };

        tokio::spawn(async move {
            let _ = ctx.append_stack(fae_agent::ContextStackDraft::new(
                meta.clone(),
                fae_agent::ContextStackPhase::Started,
            ));
            let runtime_id = Self::ID.to_string();
            if meta.publisher.is_empty() {
                meta.publisher = runtime_id.clone();
            }
            let response_ctx = ctx.clone();
            let error_meta = meta.clone();
            let result = {
                let execution = tool.exec(&ctx, req);
                tokio::pin!(execution);
                tokio::select! {
                    result = &mut execution => result,
                    reason = ctx.cancellation() => {
                        // A delegated invocation can propagate stop before
                        // its future is dropped. Keep the grace period bounded
                        // even when a tool hook wraps the invocation.
                        if propagate_stop {
                            let grace = crate::tools::REMOTE_AGENT_STOP_TIMEOUT + std::time::Duration::from_secs(1);
                            let _ = tokio::time::timeout(grace, &mut execution).await;
                        }
                        Err(anyhow::anyhow!("{}", reason))
                    }
                }
            }
            .map(|resp| {
                let response = TaskResp {
                    ctx: response_ctx,
                    meta,
                    resp,
                }
                .into_response();
                Event {
                    from_rt_id: runtime_id.clone(),
                    event_type: EventType::TaskResult(response),
                }
            });

            match result {
                Ok(event) => {
                    if let Err(err) = event_sender.send(event).await {
                        wd_log::log_error_ln!("send tool task result failed: {:?}", err);
                    }
                }
                Err(error) => {
                    let event = Event {
                        from_rt_id: runtime_id,
                        event_type: EventType::TaskError(TaskError {
                            ctx,
                            meta: error_meta,
                            error: error.to_string(),
                        }),
                    };
                    if let Err(error) = event_sender.send(event).await {
                        wd_log::log_error_ln!("send tool task error failed: {:?}", error);
                    }
                }
            }
        });

        Ok(())
    }

    async fn exec(&self, task: TaskReq<ToolRequest>) -> fae_agent::Result<TaskResp<ToolResponse>> {
        self.exec_tool(task).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fae_agent::{TaskMeta, hook::tools_hook::ToolsHookBuilder};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct CountingTools {
        execs: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tools for CountingTools {
        fn toolsets(&self) -> Vec<&str> {
            vec!["test__echo"]
        }

        async fn desc(&self, _ctx: &Ctx, tool_name: &str) -> anyhow::Result<Value> {
            Ok(serde_json::json!({ "name": tool_name }))
        }

        async fn exec(&self, _ctx: &Ctx, _req: ToolRequest) -> anyhow::Result<ToolResponse> {
            self.execs.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResponse::with_result("ok".to_string()))
        }
    }

    struct CountingToolsHookBuilder {
        builds: Arc<AtomicUsize>,
        descriptions: Arc<AtomicUsize>,
        executions: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ToolsHookBuilder for CountingToolsHookBuilder {
        async fn build(&self, tools: Arc<dyn Tools>) -> Arc<dyn Tools> {
            self.builds.fetch_add(1, Ordering::SeqCst);
            Arc::new(CountingToolsHook {
                tools,
                descriptions: self.descriptions.clone(),
                executions: self.executions.clone(),
            })
        }
    }

    #[derive(Debug)]
    struct CountingToolsHook {
        tools: Arc<dyn Tools>,
        descriptions: Arc<AtomicUsize>,
        executions: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tools for CountingToolsHook {
        fn toolsets(&self) -> Vec<&str> {
            self.tools.toolsets()
        }

        async fn desc(&self, ctx: &Ctx, tool_name: &str) -> anyhow::Result<Value> {
            self.descriptions.fetch_add(1, Ordering::SeqCst);
            self.tools.desc(ctx, tool_name).await
        }

        async fn exec(&self, ctx: &Ctx, req: ToolRequest) -> anyhow::Result<ToolResponse> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            self.tools.exec(ctx, req).await
        }
    }

    fn tool_task(id: &str) -> TaskReq<ToolRequest> {
        TaskReq {
            ctx: Ctx::new(Arc::new(ContextNull)),
            meta: TaskMeta {
                id: id.to_string(),
                ty: TaskType::Tool,
                ..Default::default()
            },
            req: ToolRequest::new("test__echo".to_string(), "{}".to_string()),
        }
    }

    #[tokio::test]
    async fn builds_tools_hooks_for_every_operation() {
        let builds = Arc::new(AtomicUsize::new(0));
        let descriptions = Arc::new(AtomicUsize::new(0));
        let hook_executions = Arc::new(AtomicUsize::new(0));
        let tool_executions = Arc::new(AtomicUsize::new(0));
        let mut runtime = ToolsRuntime::new();
        runtime.add_tool(Box::new(CountingTools {
            execs: tool_executions.clone(),
        }));
        runtime.add_tools_hook(CountingToolsHookBuilder {
            builds: builds.clone(),
            descriptions: descriptions.clone(),
            executions: hook_executions.clone(),
        });

        runtime
            .select(TaskType::Tool, "test__echo".to_string())
            .await
            .unwrap();
        runtime.exec(tool_task("exec")).await.unwrap();

        let receiver = runtime.watch().await.unwrap();
        runtime.spawn(tool_task("spawn")).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), receiver.recv())
            .await
            .expect("spawned tool did not produce an event")
            .unwrap();

        assert_eq!(builds.load(Ordering::SeqCst), 3);
        assert_eq!(descriptions.load(Ordering::SeqCst), 1);
        assert_eq!(hook_executions.load(Ordering::SeqCst), 2);
        assert_eq!(tool_executions.load(Ordering::SeqCst), 2);
    }
}
