mod agent;
mod command;
mod file;
mod http;
mod memory;
mod python;
mod session;
mod timer;
mod todo;
mod volcengine_search;
mod workflow;

use std::{path::PathBuf, sync::Arc};

use crate::ToolsRuntime;
use fae_agent::{Ctx, ToolRequest, ToolResponse, Tools};
use serde_json::{Value, json};

pub use agent::AgentTool;
pub(crate) use agent::REMOTE_AGENT_STOP_TIMEOUT;
pub use command::{ApplyPatchTool, ExecuteCommandTool};
pub use file::{ListDirectoryTool, ReadFileTool, WriteFileTool};
pub use http::SendHttpRequestTool;
pub use memory::MemoryUpdateTool;
pub use python::ExecutePythonTool;
pub use timer::TimerTool;
pub use todo::TodoTool;
pub use volcengine_search::VolcengineSearchTool;
pub use workflow::WorkflowTool;

macro_rules! default_tool_names {
    ($($tool:ident = $name:literal),+ $(,)?) => {
        $(pub const $tool: &str = $name;)+
        pub const DEFAULT_TOOL_NAMES: &[&str] = &[$($tool),+];
        const DEFAULT_TOOL_ALIASES: &[(&str, &str)] = &[
            $((concat!("default__", $name), $tool)),+
        ];
    };
}

default_tool_names!(
    EXECUTE_COMMAND = "execute_command",
    READ_FILE = "read_file",
    WRITE_FILE = "write_file",
    LIST_DIRECTORY = "list_directory",
    APPLY_PATCH = "apply_patch",
    SEND_HTTP_REQUEST = "send_http_request",
    EXECUTE_PYTHON = "execute_python",
    WORKFLOW = "workflow",
    AGENT = "agent",
    SESSION = "session",
    MEMORY_UPDATE = "memory_update",
    TODO = "todo",
    TIMER = "timer",
    VOLCENGINE_SEARCH = "volcengine_search",
);

pub fn register_default_tools(runtime: &mut ToolsRuntime) {
    runtime.add_tool(Box::new(DefaultTools::default()));
}

#[derive(Debug, Default)]
pub struct DefaultTools {
    execute_command: ExecuteCommandTool,
    read_file: ReadFileTool,
    write_file: WriteFileTool,
    list_directory: ListDirectoryTool,
    apply_patch: ApplyPatchTool,
    send_http_request: SendHttpRequestTool,
    execute_python: ExecutePythonTool,
    workflow: WorkflowTool,
    agent: AgentTool,
    session: session::SessionTool,
    memory_update: MemoryUpdateTool,
    todo: TodoTool,
    timer: TimerTool,
    volcengine_search: VolcengineSearchTool,
}

impl DefaultTools {
    pub fn with_host_dir(host_dir: impl Into<PathBuf>) -> Self {
        Self {
            todo: TodoTool::with_host_dir(host_dir),
            ..Default::default()
        }
    }

    pub fn with_session_runtime(mut self, runtime: Arc<crate::SessionRuntime>) -> Self {
        self.session.runtime = Some(runtime);
        self
    }
}

#[async_trait::async_trait]
impl Tools for DefaultTools {
    fn toolsets(&self) -> Vec<&str> {
        DEFAULT_TOOL_NAMES
            .iter()
            .copied()
            .chain(DEFAULT_TOOL_ALIASES.iter().map(|&(alias, _)| alias))
            .collect()
    }

    async fn desc(&self, ctx: &Ctx, tool_name: &str) -> anyhow::Result<Value> {
        let mut description = match effective_tool_name(tool_name) {
            EXECUTE_COMMAND => self.execute_command.desc(ctx, tool_name).await,
            READ_FILE => self.read_file.desc(ctx, tool_name).await,
            WRITE_FILE => self.write_file.desc(ctx, tool_name).await,
            LIST_DIRECTORY => self.list_directory.desc(ctx, tool_name).await,
            APPLY_PATCH => self.apply_patch.desc(ctx, tool_name).await,
            SEND_HTTP_REQUEST => self.send_http_request.desc(ctx, tool_name).await,
            EXECUTE_PYTHON => self.execute_python.desc(ctx, tool_name).await,
            WORKFLOW => self.workflow.desc(ctx, tool_name).await,
            AGENT => self.agent.desc(ctx, tool_name).await,
            SESSION => self.session.desc(ctx, tool_name).await,
            MEMORY_UPDATE => self.memory_update.desc(ctx, tool_name).await,
            TODO => self.todo.desc(ctx, tool_name).await,
            TIMER => self.timer.desc(ctx, tool_name).await,
            VOLCENGINE_SEARCH => self.volcengine_search.desc(ctx, tool_name).await,
            _ => Err(unsupported_tool(tool_name)),
        }?;
        let readiness = match effective_tool_name(tool_name) {
            READ_FILE | WRITE_FILE | LIST_DIRECTORY => json!({"status": "available"}),
            VOLCENGINE_SEARCH
                if std::env::var("ARK_WEB_SEARCH_APIKEY")
                    .map_or(true, |value| value.trim().is_empty()) =>
            {
                json!({"status": "missing_configuration", "missing_configuration": ["ARK_WEB_SEARCH_APIKEY"]})
            }
            _ => json!({"status": "unverified"}),
        };
        description["readiness"] = readiness;
        Ok(description)
    }

    async fn exec(&self, ctx: &Ctx, req: ToolRequest) -> anyhow::Result<ToolResponse> {
        let tool_name = request_tool_name(&req).to_string();

        match tool_name.as_str() {
            EXECUTE_COMMAND => self.execute_command.exec(ctx, req).await,
            READ_FILE => self.read_file.exec(ctx, req).await,
            WRITE_FILE => self.write_file.exec(ctx, req).await,
            LIST_DIRECTORY => self.list_directory.exec(ctx, req).await,
            APPLY_PATCH => self.apply_patch.exec(ctx, req).await,
            SEND_HTTP_REQUEST => self.send_http_request.exec(ctx, req).await,
            EXECUTE_PYTHON => self.execute_python.exec(ctx, req).await,
            WORKFLOW => self.workflow.exec(ctx, req).await,
            AGENT
                if matches!(
                    req.invocation(),
                    Some(fae_agent::ToolInvocation::Session(_))
                ) =>
            {
                self.session.exec(ctx, req).await
            }
            AGENT => self.agent.exec(ctx, req).await,
            SESSION => self.session.exec(ctx, req).await,
            MEMORY_UPDATE => self.memory_update.exec(ctx, req).await,
            TODO => self.todo.exec(ctx, req).await,
            TIMER => self.timer.exec(ctx, req).await,
            VOLCENGINE_SEARCH => self.volcengine_search.exec(ctx, req).await,
            _ => Err(unsupported_tool(req.get_tool_name())),
        }
    }
}

fn parse_arguments<T>(arguments: &str) -> Result<T, fae_agent::ToolResponse>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_str(arguments).map_err(|err| {
        fae_agent::ToolResponse::with_error(400, format!("invalid arguments: {err}"))
    })
}

fn ok_json(value: impl serde::Serialize) -> anyhow::Result<fae_agent::ToolResponse> {
    Ok(fae_agent::ToolResponse::with_result(serde_json::to_string(
        &value,
    )?))
}

fn effective_tool_name(name: &str) -> &str {
    DEFAULT_TOOL_ALIASES
        .iter()
        .find_map(|&(alias, tool)| (name == alias).then_some(tool))
        .unwrap_or(name)
}

fn request_tool_name(req: &fae_agent::ToolRequest) -> &str {
    effective_tool_name(req.get_tool_name())
}

pub(crate) fn unsupported_tool(tool_name: &str) -> anyhow::Error {
    anyhow::anyhow!("unsupported tool `{tool_name}`")
}

fn execution_workspace(ctx: &Ctx) -> anyhow::Result<PathBuf> {
    if let Ok(scope) = ctx.scope() {
        if let Some(workspace) = &scope.workspace {
            return Ok(workspace.clone());
        }
        if let Some(binding) = &scope.timer_execution {
            return Ok(binding.workspace.clone());
        }
    }
    Ok(std::env::current_dir()?)
}

fn resolve_execution_path(ctx: &Ctx, path: PathBuf) -> anyhow::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(execution_workspace(ctx)?.join(path))
    }
}

fn command_cwd(ctx: &Ctx, cwd: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    match cwd {
        Some(path) => resolve_execution_path(ctx, path),
        None => execution_workspace(ctx),
    }
}
