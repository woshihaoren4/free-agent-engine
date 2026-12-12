use super::routing::{Point, Selection, unique};
use super::*;
use crate::{
    hook::{SingleAgentHook, SingleAgentHookBuilder, SingleAgentHookContext},
    *,
};
use async_openai::types::chat::CreateChatCompletionRequest;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct PluginAdapter {
    pub manager: Arc<PluginManager>,
}
impl PluginAdapter {
    pub fn new(manager: Arc<PluginManager>) -> Self {
        Self { manager }
    }
    fn snapshot(&self, ctx: &Ctx) -> anyhow::Result<Arc<PluginSnapshot>> {
        if let Some(binding) = ctx.plugin_execution() {
            return Ok(binding.snapshot.clone());
        }
        anyhow::ensure!(
            ctx.scope().ok().is_none_or(|s| s.execution.is_none()),
            "execution plugin snapshot is not bound"
        );
        // Definition inspection outside an Execution uses the current manager snapshot.
        Ok(self.manager.snapshot())
    }
    async fn invoke(
        &self,
        ctx: &Ctx,
        point: Point,
        method: &str,
        name: &str,
        mut value: PluginValue,
    ) -> anyhow::Result<PluginValue> {
        for selection in self.snapshot(ctx)?.matching(point, name) {
            value = invoke_selected(&selection, ctx, point, method, name, value).await?;
            if point == Point::SingleAgent
                && method == "on_query"
                && matches!(&*ctx.state().current(), ContextState::Succeeded { .. })
            {
                break;
            }
        }
        Ok(value)
    }
    async fn agent<T: Serialize + DeserializeOwned + Send>(
        &self,
        ctx: &SingleAgentHookContext<'_>,
        method: &str,
        value: T,
    ) -> anyhow::Result<T> {
        let result = self
            .invoke(
                ctx.ctx,
                Point::SingleAgent,
                method,
                &ctx.agent.name,
                PluginValue::Json(serde_json::to_value(value)?),
            )
            .await?;
        match result {
            PluginValue::Json(v) => Ok(serde_json::from_value(v)?),
            _ => anyhow::bail!("invalid plugin result"),
        }
    }
    pub async fn try_model(
        &self,
        ctx: &Ctx,
        request: CreateChatCompletionRequest,
    ) -> anyhow::Result<Option<ModelResponse>> {
        let point = Point::Models;
        let name = &request.model;
        let Some(selection) = unique(self.snapshot(ctx)?.matching(point, name), point, name)?
        else {
            return Ok(None);
        };
        match invoke_selected(
            &selection,
            ctx,
            point,
            "exec",
            name,
            PluginValue::Json(serde_json::to_value(&request)?),
        )
        .await?
        {
            PluginValue::Model(response) => Ok(Some(response)),
            _ => anyhow::bail!("invalid plugin model response"),
        }
    }
    pub async fn model(
        &self,
        ctx: &Ctx,
        request: CreateChatCompletionRequest,
    ) -> anyhow::Result<ModelResponse> {
        let model = request.model.clone();
        self.try_model(ctx, request)
            .await?
            .ok_or_else(|| anyhow::anyhow!("plugin_model_not_found: {model}"))
    }
    pub fn tool(&self, ctx: &Ctx, name: &str) -> anyhow::Result<Option<Arc<dyn Tools>>> {
        let point = Point::Tools;
        Ok(
            unique(self.snapshot(ctx)?.matching(point, name), point, name)?.map(|selection| {
                Arc::new(PluginTools {
                    selection,
                    name: name.into(),
                }) as Arc<dyn Tools>
            }),
        )
    }
}

async fn invoke_selected(
    selection: &Selection,
    ctx: &Ctx,
    point: Point,
    method: &str,
    name: &str,
    value: PluginValue,
) -> anyhow::Result<PluginValue> {
    let root = ctx
        .plugin_execution()
        .and_then(|binding| binding.root.upgrade())
        .unwrap_or_else(|| ctx.clone());
    selection
        .node
        .executor
        .invoke(
            ctx,
            &root,
            point.as_str(),
            method,
            Some(name),
            &selection.members,
            value,
        )
        .await
}
#[async_trait::async_trait]
impl SingleAgentHookBuilder for PluginAdapter {
    async fn build(&self) -> Arc<dyn SingleAgentHook> {
        Arc::new(self.clone())
    }
}
#[async_trait::async_trait]
impl crate::hook::ModelHook for PluginAdapter {
    async fn exec(
        &self,
        ctx: &Ctx,
        request: CreateChatCompletionRequest,
    ) -> anyhow::Result<ModelResponse> {
        self.model(ctx, request).await
    }
}
#[async_trait::async_trait]
impl SingleAgentHook for PluginAdapter {
    async fn on_query(&self, c: &SingleAgentHookContext<'_>, v: String) -> anyhow::Result<String> {
        self.agent(c, "on_query", v).await
    }
    async fn on_prompt(&self, c: &SingleAgentHookContext<'_>, v: String) -> anyhow::Result<String> {
        self.agent(c, "on_prompt", v).await
    }
    async fn on_memory(
        &self,
        c: &SingleAgentHookContext<'_>,
        v: Vec<UserMemory>,
    ) -> anyhow::Result<Vec<UserMemory>> {
        self.agent(c, "on_memory", v).await
    }
    async fn on_history(
        &self,
        c: &SingleAgentHookContext<'_>,
        v: Vec<SessionMessage>,
    ) -> anyhow::Result<Vec<SessionMessage>> {
        self.agent(c, "on_history", v).await
    }
    async fn on_compression(
        &self,
        c: &SingleAgentHookContext<'_>,
        v: CreateChatCompletionRequest,
    ) -> anyhow::Result<CreateChatCompletionRequest> {
        self.agent(c, "on_compression", v).await
    }
    async fn on_model_req(
        &self,
        c: &SingleAgentHookContext<'_>,
        v: CreateChatCompletionRequest,
    ) -> anyhow::Result<CreateChatCompletionRequest> {
        self.agent(c, "on_model_req", v).await
    }
    async fn on_tools_req(
        &self,
        c: &SingleAgentHookContext<'_>,
        mut v: ToolRequest,
    ) -> anyhow::Result<ToolRequest> {
        let invocation = v.take_invocation();
        let result: ToolRequest = self.agent(c, "on_tools_req", v).await?;
        Ok(if let Some(i) = invocation {
            result.with_invocation(i)
        } else {
            result
        })
    }
    async fn on_tools_resp(
        &self,
        c: &SingleAgentHookContext<'_>,
        v: ToolResponse,
    ) -> anyhow::Result<ToolResponse> {
        match self
            .invoke(
                c.ctx,
                Point::SingleAgent,
                "on_tools_resp",
                &c.agent.name,
                PluginValue::Tool(v),
            )
            .await?
        {
            PluginValue::Tool(v) => Ok(v),
            _ => anyhow::bail!("invalid plugin tool response"),
        }
    }
    async fn on_model_resp(
        &self,
        c: &SingleAgentHookContext<'_>,
        v: ModelResponse,
    ) -> anyhow::Result<ModelResponse> {
        match self
            .invoke(
                c.ctx,
                Point::SingleAgent,
                "on_model_resp",
                &c.agent.name,
                PluginValue::Model(v),
            )
            .await?
        {
            PluginValue::Model(v) => Ok(v),
            _ => anyhow::bail!("invalid plugin model response"),
        }
    }
    async fn on_save(
        &self,
        c: &SingleAgentHookContext<'_>,
        v: Vec<SessionMessage>,
    ) -> anyhow::Result<Vec<SessionMessage>> {
        self.agent(c, "on_save", v).await
    }
}
#[derive(Debug)]
struct PluginTools {
    selection: Selection,
    name: String,
}
#[async_trait::async_trait]
impl Tools for PluginTools {
    fn toolsets(&self) -> Vec<&str> {
        vec![&self.name]
    }
    async fn desc(&self, ctx: &Ctx, name: &str) -> anyhow::Result<Value> {
        anyhow::ensure!(name == self.name, "unsupported tool `{name}`");
        match invoke_selected(
            &self.selection,
            ctx,
            Point::Tools,
            "desc",
            name,
            PluginValue::Json(name.into()),
        )
        .await?
        {
            PluginValue::Json(v) => {
                anyhow::ensure!(v.is_object(), "invalid tool description");
                Ok(v)
            }
            _ => anyhow::bail!("invalid tool description"),
        }
    }
    async fn exec(&self, ctx: &Ctx, req: ToolRequest) -> anyhow::Result<ToolResponse> {
        let name = req.get_tool_name();
        anyhow::ensure!(name == self.name, "unsupported tool `{name}`");
        match invoke_selected(
            &self.selection,
            ctx,
            Point::Tools,
            "exec",
            name,
            PluginValue::Json(serde_json::to_value(&req)?),
        )
        .await?
        {
            PluginValue::Tool(v) => Ok(v),
            _ => anyhow::bail!("invalid tool response"),
        }
    }
}
