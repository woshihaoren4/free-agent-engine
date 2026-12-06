mod adapters;
mod context;
mod engine;
mod engine_rt;
#[cfg(all(test, feature = "python"))]
mod plugin_tests;
pub mod session;
mod timer;
mod tools;

pub use adapters::*;
pub use context::*;
pub use engine::*;
pub use engine_rt::*;
pub use session::{SessionCoordinator, SessionFileSource, execute_session, execute_session_plan};
pub use tools::*;

impl Engine {
    pub async fn default() -> Self {
        let mut builder = EngineBuilder::new();
        let workflow_loader = fae_agent::FAEWorkflowMetadataLoader::new();

        builder.add_runtime(PlanRuntime::new());
        builder.add_runtime(WorkflowRuntime::with_metadata_loader(
            workflow_loader.clone(),
        ));
        builder.add_runtime(ModelRuntime::new());
        builder.add_runtime(CompressionRuntime::default());
        builder.add_runtime(SessionRuntime::new());
        builder.add_runtime(UserMemoryRuntime::new());
        builder.add_runtime(SkillRuntime::new());
        builder.add_runtime(McpRuntime::new());

        let mut tools_runtime = ToolsRuntime::new();
        tools_runtime.add_tool(Box::new(DefaultTools::default()));
        builder.add_runtime(tools_runtime);

        builder.add_plan_builder(fae_agent::SingleAgentPlanBuilder::new());
        builder.add_plan_builder(fae_agent::WorkflowPlanBuilder::new(workflow_loader));

        builder.build().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fae_agent::{
        Ctx, EventType, FAEWorkflowMetadataLoader, SessionEventData, SessionIo, TaskMeta, TaskReq,
        TaskResp, TaskType, ToolRequest, ToolRespItem, ToolResponse, UserMemoryQuery,
        UserMemoryResponse, WorkflowAction, WorkflowEnv, WorkflowMetadataBuilder,
    };
    use serde_json::{Value, json};
    use std::time::Duration;

    async fn engine_with_workflow(loader: FAEWorkflowMetadataLoader) -> Engine {
        let home_dir = loader.home_dir().to_path_buf();
        let mut builder = EngineBuilder::new();
        builder.add_runtime(PlanRuntime::new());
        builder.add_runtime(WorkflowRuntime::with_metadata_loader(loader.clone()));
        builder.add_runtime(ModelRuntime::new());
        builder.add_runtime(CompressionRuntime::default());
        builder.add_runtime(SessionRuntime::new());
        builder.add_runtime(UserMemoryRuntime::new());
        builder.add_runtime(SkillRuntime::new());
        builder.add_runtime(McpRuntime::new());

        let mut tools_runtime = ToolsRuntime::new();
        tools_runtime.add_tool(Box::new(DefaultTools::with_host_dir(home_dir)));
        builder.add_runtime(tools_runtime);

        builder.add_plan_builder(fae_agent::SingleAgentPlanBuilder::new());
        builder.add_plan_builder(fae_agent::WorkflowPlanBuilder::new(loader));
        builder.build().await
    }

    fn tool_task(ctx: Ctx, tool_name: &str, arguments: Value) -> TaskReq<ToolRequest> {
        if ctx.scope().is_err() {
            ctx.bind_scope(fae_agent::ContextScope::root(fae_agent::DEFAULT_USER_ID))
                .unwrap();
        }
        TaskReq {
            ctx,
            meta: TaskMeta {
                ty: TaskType::Tool,
                ..Default::default()
            },
            req: ToolRequest::new(tool_name.to_string(), arguments.to_string()),
        }
    }

    async fn completed_json(mut response: ToolResponse) -> anyhow::Result<Value> {
        match response.next().await? {
            ToolRespItem::Completed(output) => Ok(serde_json::from_str(&output)?),
            ToolRespItem::Streaming(output) => {
                anyhow::bail!("expected completed tool response, got streaming item: {output}")
            }
        }
    }

    #[tokio::test]
    async fn test_default_engine_executes_read_file_tool_bits_ut() -> anyhow::Result<()> {
        let engine = Engine::default().await;
        let lib_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs");
        let task = tool_task(
            engine.ctx(),
            READ_FILE,
            json!({
                "path": lib_path,
                "max_bytes": 256
            }),
        );

        let response = engine.rt().exec::<ToolRequest, ToolResponse>(task).await?;
        let output = completed_json(response.resp).await?;

        assert_eq!(output["truncated"], true);
        assert!(
            output["content"]
                .as_str()
                .unwrap_or_default()
                .contains("mod engine;")
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_workflow_runtime_queries_metadata_by_name_bits_ut() -> anyhow::Result<()> {
        let mut metadata_builder =
            WorkflowMetadataBuilder::new("query-workflow", "Query workflow metadata");
        metadata_builder.start("start", "end")?;
        metadata_builder.end("end", Some(json!("done")))?;
        let expected = metadata_builder.build()?;

        let loader = FAEWorkflowMetadataLoader::new();
        loader.add(expected.clone())?;
        let engine = engine_with_workflow(loader).await;

        let actual = engine
            .rt()
            .select::<String, fae_agent::WorkflowMetadata>(
                TaskType::Workflow,
                "query-workflow".to_string(),
            )
            .await?;

        assert_eq!(actual.to_json()?, expected.to_json()?);
        Ok(())
    }

    #[tokio::test]
    async fn test_configured_engine_executes_workflow_bits_ut() -> anyhow::Result<()> {
        let mut builder = WorkflowMetadataBuilder::new("read-file-workflow", "Read part of a file");
        builder.start("start", "read")?;
        builder.execute(
            "read",
            WorkflowAction::Tool {
                tool_name: READ_FILE.to_string(),
                arguments: json!({
                    "path": "{$input.path}",
                    "max_bytes": 64
                }),
            },
            "end",
        )?;
        builder.end("end", Some(json!("{$read.truncated}")))?;

        let input = json!({
            "path": std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs")
        });
        let loader = FAEWorkflowMetadataLoader::new();
        let engine = engine_with_workflow(loader.clone()).await;
        loader.add(builder.build()?)?;
        let (env, session) = WorkflowEnv::new("read-file-workflow", input);
        let (_, output) = engine.invoke::<_, Value>(env).await?;

        assert_eq!(output, json!(true));
        for expected_node in ["start", "read", "end"] {
            let event = session
                .answer()
                .await?
                .ok_or_else(|| anyhow::anyhow!("workflow session ended unexpectedly"))?;
            assert_eq!(event.node_id.as_deref(), Some(expected_node));
            assert!(matches!(
                event.event_data().unwrap(),
                SessionEventData::NodeCompleted { .. }
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_workflow_is_callable_as_a_tool_bits_ut() -> anyhow::Result<()> {
        let mut workflow =
            WorkflowMetadataBuilder::new("tool-workflow", "Run a workflow through the tool");
        workflow.start("start", "end")?;
        workflow.end("end", Some(json!({"value": "{$input.value}"})))?;

        let loader = FAEWorkflowMetadataLoader::new();
        loader.add(workflow.build()?)?;
        let engine = engine_with_workflow(loader).await;
        let response = engine
            .rt()
            .exec::<ToolRequest, ToolResponse>(tool_task(
                engine.ctx(),
                WORKFLOW,
                json!({
                    "workflow_id": "tool-workflow",
                    "input": {"value": 42}
                }),
            ))
            .await?;

        assert_eq!(completed_json(response.resp).await?, json!({"value": 42}));
        Ok(())
    }

    #[tokio::test]
    async fn test_default_tools_expose_specialized_tools_bits_ut() -> anyhow::Result<()> {
        let engine = Engine::default().await;

        for tool_name in [AGENT, WORKFLOW, MEMORY_UPDATE, TODO] {
            let description = engine
                .rt()
                .select::<String, Value>(TaskType::Tool, tool_name.to_string())
                .await?;
            assert_eq!(description["name"], tool_name);
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_memory_update_tool_supports_crud_bits_ut() -> anyhow::Result<()> {
        let host = std::env::temp_dir().join(format!(
            "fae-memory-tool-{}-{}",
            std::process::id(),
            wd_tools::uuid::v4()
        ));
        let mut builder = EngineBuilder::new();
        builder.add_runtime(UserMemoryRuntime::with_host_dir(&host));
        let mut tools = ToolsRuntime::new();
        tools.add_tool(Box::new(DefaultTools::with_host_dir(&host)));
        builder.add_runtime(tools);
        let engine = builder.build().await;
        let memory_ctx = engine.ctx_with_scope(fae_agent::ContextScope::root("alice"))?;

        let response = engine
            .rt()
            .exec::<ToolRequest, ToolResponse>(TaskReq {
                ctx: memory_ctx.clone(),
                meta: TaskMeta {
                    ty: TaskType::Tool,
                    ..Default::default()
                },
                req: ToolRequest::new(
                    MEMORY_UPDATE.to_string(),
                    json!({
                        "category": "preference",
                        "content": "Prefers concise answers",
                        "confidence": "user_stated"
                    })
                    .to_string(),
                ),
            })
            .await?;
        let output = completed_json(response.resp).await?;
        assert_eq!(output["Updated"]["memory"]["id"], 1);

        let update = tool_task(
            memory_ctx.clone(),
            MEMORY_UPDATE,
            json!({
                "operation": "update",
                "id": 1,
                "category": "preference",
                "content": "Prefers concise technical answers",
                "confidence": "user_confirmed"
            }),
        );
        let response = engine
            .rt()
            .exec::<ToolRequest, ToolResponse>(TaskReq {
                req: update.req,
                ..update
            })
            .await?;
        let output = completed_json(response.resp).await?;
        assert_eq!(output["Updated"]["created"], false);

        let query = tool_task(
            memory_ctx.clone(),
            MEMORY_UPDATE,
            json!({"operation": "query"}),
        );
        let response = engine
            .rt()
            .exec::<ToolRequest, ToolResponse>(TaskReq {
                req: query.req,
                ..query
            })
            .await?;
        let output = completed_json(response.resp).await?;
        assert_eq!(
            output["Memories"]["memories"][0]["content"],
            "Prefers concise technical answers"
        );

        let memories = engine
            .rt()
            .select::<_, UserMemoryResponse>(TaskType::Memory, UserMemoryQuery::new("alice"))
            .await?;
        let UserMemoryResponse::Memories { memories, .. } = memories else {
            anyhow::bail!("expected memories response");
        };
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].content, "Prefers concise technical answers");

        let delete = tool_task(
            memory_ctx.clone(),
            MEMORY_UPDATE,
            json!({"operation": "delete", "id": 1}),
        );
        let response = engine
            .rt()
            .exec::<ToolRequest, ToolResponse>(TaskReq {
                req: delete.req,
                ..delete
            })
            .await?;
        let output = completed_json(response.resp).await?;
        assert_eq!(output["Deleted"]["memory"]["id"], 1);

        let memories = engine
            .rt()
            .select::<_, UserMemoryResponse>(TaskType::Memory, UserMemoryQuery::new("alice"))
            .await?;
        let UserMemoryResponse::Memories { memories, .. } = memories else {
            anyhow::bail!("expected memories response");
        };
        assert!(memories.is_empty());

        engine.exit().await?;
        let _ = tokio::fs::remove_dir_all(host).await;
        Ok(())
    }

    #[tokio::test]
    async fn test_configured_engine_executes_nested_workflow_bits_ut() -> anyhow::Result<()> {
        let mut child = WorkflowMetadataBuilder::new("child", "Return a child workflow result");
        child.start("start", "end")?;
        child.end("end", Some(json!("{$input.value}")))?;

        let mut parent = WorkflowMetadataBuilder::new("parent", "Invoke a child workflow");
        parent.start("start", "nested")?;
        parent.execute(
            "nested",
            WorkflowAction::Workflow {
                workflow_id: "child".to_string(),
                input: json!({
                    "value": "{$input.child_value}"
                }),
            },
            "end",
        )?;
        parent.end("end", Some(json!({"nested": "{$nested}"})))?;
        let loader = FAEWorkflowMetadataLoader::new();
        let engine = engine_with_workflow(loader.clone()).await;
        loader.add(parent.build()?)?;
        loader.add(child.build()?)?;
        let (env, _) = WorkflowEnv::new("parent", json!({"child_value": 42}));
        let (ctx, output) = engine.invoke::<_, Value>(env).await?;

        assert_eq!(output, json!({"nested": 42}));
        let stacks = ctx.stacks(fae_agent::ContextStackQuery {
            tree: true,
            limit: Some(1024),
            ..Default::default()
        })?;
        assert!(
            stacks
                .iter()
                .any(|entry| entry.task_meta.executor == PlanRuntime::ID)
        );
        assert!(
            stacks
                .iter()
                .any(|entry| entry.task_meta.executor == WorkflowRuntime::ID)
        );
        assert!(
            stacks
                .iter()
                .any(|entry| entry.scope_id != ctx.scope().unwrap().scope_id)
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_default_engine_spawns_list_directory_tool_bits_ut() -> anyhow::Result<()> {
        let engine = Engine::default().await;
        let rt = engine.rt();
        let receiver = rt.watch().await?;
        let task = tool_task(
            engine.ctx(),
            LIST_DIRECTORY,
            json!({
                "path": env!("CARGO_MANIFEST_DIR")
            }),
        );

        rt.spawn(task).await?;

        let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv()).await??;
        let EventType::TaskResult(mut response) = event.event_type else {
            anyhow::bail!("expected task result event");
        };
        assert_eq!(response.meta.publisher, ToolsRuntime::ID);

        let response = TaskResp::<ToolResponse>::try_from_response(&mut response)
            .ok_or_else(|| anyhow::anyhow!("expected tool response"))?;
        let output = completed_json(response.resp).await?;
        let entries = output["entries"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("expected directory entries"))?;

        assert!(
            entries
                .iter()
                .any(|entry| entry["name"].as_str() == Some("Cargo.toml"))
        );

        Ok(())
    }
}
