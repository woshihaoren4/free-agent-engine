use super::*;

#[derive(Debug, Clone)]
pub(in crate::plan::single_agent) struct ResolvedSubAgent {
    pub(in crate::plan::single_agent) agent_id: String,
    pub(in crate::plan::single_agent) desc: String,
    pub(in crate::plan::single_agent) source: SubAgentRoute,
}

#[derive(Debug, Clone)]
pub(in crate::plan::single_agent) struct ResolvedWorkflow {
    pub(in crate::plan::single_agent) workflow_id: String,
    pub(in crate::plan::single_agent) desc: String,
}

pub fn session_tool_definition(targets: &[String], can_manage: bool) -> Value {
    let operations: &[&str] = if can_manage {
        &["get", "list", "run", "update"]
    } else if targets.is_empty() {
        &["get"]
    } else {
        &["get", "run"]
    };
    let mut definition = serde_json::json!({
        "name": SESSION_TOOL_NAME,
        "description": "Inspect or manage sessions and delegate tasks to configured Agents. Use get with callback_id to read the status and result of an asynchronous run.",
        "parameters": {
            "type": "object",
            "properties": {
                "operation": {"type": "string", "enum": operations},
                "session_id": {"type": "string", "description": "Session identifier. For get and update, omission selects the current session."},
                "agent_id": {"type": "string", "description": "Run target. Required when creating a new session."},
                "callback_id": {"type": "string"},
                "user_id": {"type": "string", "description": "For get and list only."},
                "status": {"type": "string", "enum": ["new", "running", "waiting", "archived"]},
                "time": {"type": "object", "properties": {"from": {"type": "string"}, "to": {"type": "string"}}, "additionalProperties": false},
                "regex": {"type": "string", "description": "Match session name or description."},
                "limit": {"type": "integer"},
                "cursor": {"type": "string"},
                "input": {"type": "array", "description": "Text and image content for run.", "items": {"oneOf": [
                    {"type": "object", "properties": {"type": {"const": "text"}, "text": {"type": "string"}}, "required": ["type", "text"], "additionalProperties": false},
                    {"type": "object", "properties": {"type": {"const": "resource"}, "resource": {"type": "object", "properties": {"uri": {"type": "string"}, "media_type": {"type": "string"}, "name": {"type": "string"}}, "required": ["uri", "media_type"], "additionalProperties": false}}, "required": ["type", "resource"], "additionalProperties": false}
                ]}},
                "steer": {"type": "boolean"},
                "name": {"type": "string"},
                "desc": {"type": ["string", "null"], "description": "Session purpose; update accepts null to clear it."},
                "workspace": {"type": "string"},
                "archive": {"type": "boolean"}
            },
            "required": ["operation"],
            "additionalProperties": false
        }
    });
    if !targets.is_empty() {
        definition["parameters"]["properties"]["agent_id"]["enum"] = serde_json::json!(targets);
    }
    definition
}

pub(in crate::plan::single_agent) fn workflow_tool_definition(
    workflows: &[ResolvedWorkflow],
) -> ChatCompletionTools {
    ChatCompletionTools::Function(async_openai::types::chat::ChatCompletionTool {
        function: FunctionObject {
            name: WORKFLOW_TOOL_NAME.to_string(),
            description: Some("Run a configured workflow and return its final JSON output.".into()),
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "workflow_id": {
                        "type": "string",
                        "enum": workflows
                            .iter()
                            .map(|workflow| workflow.workflow_id.clone())
                            .collect::<Vec<_>>()
                    },
                    "input": {
                        "description": "JSON input passed to the workflow."
                    }
                },
                "required": ["workflow_id"],
                "additionalProperties": false
            })),
            strict: Some(true),
        },
    })
}

#[derive(Debug, Clone)]
pub(in crate::plan) enum CallableRoute {
    Tool(String),
    Mcp {
        server: String,
        tool_name: String,
    },
    Agent {
        sources: HashMap<String, SubAgentRoute>,
    },
    Session {
        sources: HashMap<String, SubAgentRoute>,
    },
    Workflow {
        workflow_ids: HashSet<String>,
    },
    Orchestrated {
        message: String,
    },
}
