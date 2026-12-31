use super::runtime::python::PythonActionRuntime;
use fae_agent::{FAEWorkflowMetadataLoader, SingleAgentPlanBuilder};
use fae_engine::{
    CompressionRuntime, DefaultTools, EngineAdapters, EngineBuilder, McpRuntime, ModelRuntime,
    PlanRuntime, SessionRuntime, SkillRuntime, ToolsRuntime, UserMemoryRuntime, WorkflowRuntime,
};

pub async fn build_engine_with_snapshot(
    loader: FAEWorkflowMetadataLoader,
    mut agent_builder: SingleAgentPlanBuilder,
    timer: Option<fae_engine::TimerHandle>,
    plugins: std::sync::Arc<fae_agent::plugin::PluginManager>,
    snapshot: std::sync::Arc<fae_agent::plugin::PluginSnapshot>,
    session_runtime: SessionRuntime,
) -> anyhow::Result<EngineAdapters> {
    let home = loader.home_dir().to_path_buf();
    let mut builder = EngineBuilder::new();
    builder.add_runtime(PlanRuntime::new());
    builder.add_runtime(WorkflowRuntime::with_metadata_loader(loader.clone()));
    builder.add_runtime(ModelRuntime::new().with_plugins(plugins.clone()));
    builder.add_runtime(CompressionRuntime::default());
    let session_runtime = std::sync::Arc::new(session_runtime);
    builder.add_runtime_arc(session_runtime.clone());
    builder.add_runtime(UserMemoryRuntime::with_host_dir(&home));
    builder.add_runtime(SkillRuntime::with_host_dir(&home));
    builder.add_runtime(McpRuntime::with_mcp_dir(home.join("mcp")));
    builder.add_runtime(PythonActionRuntime::default());
    if let Some(timer) = timer {
        builder.add_runtime(timer.client());
    }
    let mut tools = ToolsRuntime::new();
    tools.add_tool(Box::new(
        DefaultTools::with_host_dir(&home).with_session_runtime(session_runtime),
    ));
    let tools = tools.with_plugins(plugins.clone());
    builder.add_runtime(tools);
    agent_builder.add_hook(fae_agent::plugin::adapter::PluginAdapter::new(
        plugins.clone(),
    ));
    builder.add_plan_builder(agent_builder);
    builder.add_plan_builder(fae_agent::WorkflowPlanBuilder::new(loader));
    fae_engine::register_native_bridges(&mut builder)?;
    builder.register_plugins(&snapshot)?;
    let mut adapters = builder.build_with_adapters().await;
    adapters.engine = adapters.engine.with_plugins(plugins);
    Ok(adapters)
}
