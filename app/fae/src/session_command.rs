use std::{fmt::Write, path::Path};

use fae_agent::{
    AgentMode, ChannelBinding, ExecutionStatus, PlanTarget, SessionCatalogRequest,
    SessionGetRequest, SessionId, SessionLifecycle, SessionMetadata, SessionOrigin, SessionOwner,
    SessionStatus, Timestamp, UserId, protocol::*,
};

use crate::{app::client, protocol::ServerConfig, session_host::LarkPrincipal};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Query {
    List(usize),
    State(String),
}

pub(crate) fn parse(text: &str) -> Option<anyhow::Result<Query>> {
    let (command, rest) = split_word(text);
    if command != "/session" {
        return None;
    }
    let (action, argument) = split_word(rest);
    match action {
        "list" => Some(if argument.is_empty() {
            Ok(Query::List(10))
        } else {
            argument
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=SESSION_LIST_MAX).contains(n))
                .map(Query::List)
                .ok_or_else(|| anyhow::anyhow!("用法：/session list [1–{SESSION_LIST_MAX}]"))
        }),
        "state" => Some(
            if argument.is_empty() || argument.chars().any(char::is_control) {
                Err(anyhow::anyhow!("用法：/session state <会话名称或 ID>"))
            } else {
                Ok(Query::State(argument.into()))
            },
        ),
        _ => None,
    }
}

fn split_word(text: &str) -> (&str, &str) {
    let text = text.trim();
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(word, rest)| (word, rest.trim()))
}

pub(crate) fn mode_request(text: &str) -> Option<anyhow::Result<(AgentMode, &str)>> {
    let (command, request) = split_word(text);
    let mode = match command {
        "/plan" => AgentMode::Plan,
        "/todo" => AgentMode::Todo,
        _ => return None,
    };
    Some(if request.is_empty() {
        Err(anyhow::anyhow!("Usage: {command} <message>"))
    } else {
        Ok((mode, request))
    })
}

impl Query {
    pub(crate) async fn run(
        self,
        home: &Path,
        server: &ServerConfig,
        principal: Option<&LarkPrincipal>,
        agent_id: &str,
    ) -> anyhow::Result<String> {
        let connection = client::Connection::local(home, server, principal.cloned());
        let user = principal
            .map(|principal| UserId::new(principal.user_id.clone()))
            .transpose()?;
        self.run_on(&connection, agent_id, user).await
    }

    pub(crate) async fn run_on(
        self,
        connection: &client::Connection,
        agent_id: &str,
        user_id: Option<UserId>,
    ) -> anyhow::Result<String> {
        let legacy = self.clone().request(agent_id);
        let owner = SessionOwner::Agent {
            agent_id: agent_id.into(),
        };
        let (first, on_missing) = match self {
            Self::List(limit) => (
                RequestPayload::SessionCatalogList(SessionCatalogRequest {
                    owner,
                    user_id,
                    limit: Some(limit),
                    status: None,
                    time: None,
                    regex: None,
                    cursor: None,
                }),
                None,
            ),
            Self::State(value) => {
                let mut request = SessionGetRequest {
                    owner,
                    user_id,
                    session_id: None,
                    name: Some(value.clone()),
                };
                let by_name = RequestPayload::SessionInspect(request.clone());
                if let Ok(id) = SessionId::new(value) {
                    request.session_id = Some(id);
                    request.name = None;
                    (RequestPayload::SessionInspect(request), Some(by_name))
                } else {
                    (by_name, None)
                }
            }
        };
        Self::format(connection.query_metadata(first, on_missing, legacy).await?)
    }

    fn request(self, agent_id: &str) -> RequestPayload {
        let agent_id = agent_id.to_owned();
        match self {
            Self::List(limit) => {
                RequestPayload::SessionList(SessionListRequest { agent_id, limit })
            }
            Self::State(name) => {
                RequestPayload::SessionState(SessionStateRequest { agent_id, name })
            }
        }
    }

    fn format(response: ResponsePayload) -> anyhow::Result<String> {
        match response {
            ResponsePayload::SessionList(sessions) => Ok(format_list(&sessions)),
            ResponsePayload::SessionState(state) => Ok(format_state(&state)),
            ResponsePayload::SessionInspect(metadata) => Ok(format_metadata(&metadata)),
            ResponsePayload::SessionCatalogList(page) => {
                let mut list = format_list(
                    &page
                        .items
                        .iter()
                        .map(|entry| SessionListItem {
                            session_id: entry.session_id.clone(),
                            name: entry.name.clone(),
                            last_used_at: entry.last_used_at.clone(),
                        })
                        .collect::<Vec<_>>(),
                );
                if !page.items.is_empty() {
                    for (index, entry) in page.items.iter().enumerate() {
                        write!(
                            list,
                            "\n{}. {} · {} · {}",
                            index + 1,
                            metadata_status(entry.status),
                            format_turns(entry),
                            entry.desc.as_deref().unwrap_or("未设置用途")
                        )
                        .unwrap();
                    }
                }
                Ok(list)
            }
            _ => anyhow::bail!("无效的会话查询响应"),
        }
    }
}

fn metadata_status(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::New => "未开始",
        SessionStatus::Running => "运行中",
        SessionStatus::Waiting => "空闲",
        SessionStatus::Archived => "已归档",
    }
}

fn format_turns(metadata: &SessionMetadata) -> String {
    let turns = metadata.turn_count;
    format!(
        "{}{} 轮",
        if turns.exact { "" } else { "至少 " },
        turns.accepted
    )
}

fn format_metadata(metadata: &SessionMetadata) -> String {
    let environment = &metadata.environment;
    let origin = match environment.origin {
        SessionOrigin::Tui => "TUI",
        SessionOrigin::Lark => "飞书",
        SessionOrigin::Sdk => "SDK",
        SessionOrigin::Timer => "Timer",
        SessionOrigin::SessionTool => "session.run",
        SessionOrigin::Unknown => "未知",
    };
    let mut text = format!(
        "会话：{}\nID：{}\n状态：{}\n用途：{}\n轮次：{}\n目标：{}\n来源：{}\n工作区：{}\n最近使用：{}",
        metadata.name,
        metadata.session_id,
        metadata_status(metadata.status),
        metadata.desc.as_deref().unwrap_or("未设置"),
        format_turns(metadata),
        metadata.target.id(),
        origin,
        environment.workspace,
        format_time(&metadata.last_used_at),
    );
    if let Some(workspace) = &environment.active_workspace {
        write!(text, "\n本轮工作区：{workspace}").unwrap();
    }
    if let Some(execution) = &metadata.latest_execution {
        write!(
            text,
            "\n最近执行：{} ({})",
            execution_status(execution.status),
            execution.execution_id
        )
        .unwrap();
    }
    text
}

fn format_time(time: &Timestamp) -> String {
    chrono::DateTime::parse_from_rfc3339(time.as_str())
        .map(|date| date.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|_| time.to_string())
}

fn format_list(sessions: &[SessionListItem]) -> String {
    if sessions.is_empty() {
        return "没有可查询的会话。".into();
    }
    let mut text = format!("最近使用的会话（{} 个）", sessions.len());
    for (index, entry) in sessions.iter().enumerate() {
        let name = entry.name.split_whitespace().collect::<Vec<_>>().join(" ");
        write!(
            text,
            "\n{}. {}【{}】",
            index + 1,
            format_time(&entry.last_used_at),
            entry.session_id,
        )
        .unwrap();
        if !name.is_empty() {
            write!(text, " {name}").unwrap();
        }
    }
    text
}

fn execution_status(status: ExecutionStatus) -> &'static str {
    match status {
        ExecutionStatus::Preparing => "准备中",
        ExecutionStatus::Running => "运行中",
        ExecutionStatus::Waiting => "等待中",
        ExecutionStatus::Stopping => "停止中",
        ExecutionStatus::Finishing => "收尾中",
        ExecutionStatus::Succeeded => "成功",
        ExecutionStatus::Failed => "失败",
        ExecutionStatus::Cancelled => "已取消",
    }
}

fn format_state(state: &SessionStateResult) -> String {
    let summary = &state.summary;
    let config = &summary.session_config;
    let latest = summary.context.latest_execution.as_ref();
    let status = match (config.lifecycle, state.online, &summary.active_execution) {
        (SessionLifecycle::Archived, _, _) => "已归档",
        (_, false, _) => "未加载",
        (_, true, Some(_)) => {
            latest.map_or("执行中", |execution| execution_status(execution.status))
        }
        _ => "空闲",
    };
    let target = match &config.target {
        PlanTarget::Agent { .. } => "Agent",
        PlanTarget::Workflow { .. } => "Workflow",
        PlanTarget::PluginPlan { .. } => "插件 Plan",
    };
    let mode = match config.options.mode {
        Some(AgentMode::Todo) => "Todo",
        Some(AgentMode::Plan) => "Plan",
        None => "默认",
    };
    let mut text = format!(
        "会话：{}\nID：{}\n状态：{}\n目标：{} / {}\n工作区：{}\n最近使用：{}",
        config.name,
        config.session_id,
        status,
        target,
        config.target.definition_id(),
        if config.workspace.root.is_empty() {
            "未知"
        } else {
            &config.workspace.root
        },
        format_time(&state.last_used_at)
    );
    if state.legacy {
        text.push_str("\n旧会话：最近使用时间取自文件，未保存完整配置和执行状态。");
    } else {
        write!(
            text,
            "\n模式：{}\n创建时间：{}\n更新时间：{}",
            mode,
            format_time(&config.created_at),
            format_time(&config.updated_at)
        )
        .unwrap();
    }
    if let Some(directory) = &config.plan_file_dir {
        write!(text, "\n方案目录：{directory}").unwrap();
    }
    for channel in &config.channels {
        match channel {
            ChannelBinding::Lark {
                chat_id, thread_id, ..
            } => {
                write!(text, "\n渠道：飞书 / {chat_id}").unwrap();
                if let Some(thread_id) = thread_id {
                    write!(text, " / {thread_id}").unwrap();
                }
            }
            ChannelBinding::Tui { client_id } => write!(text, "\n渠道：TUI / {client_id}").unwrap(),
            ChannelBinding::Sdk { client_id } => write!(text, "\n渠道：SDK / {client_id}").unwrap(),
        }
    }
    if let Some(execution) = latest {
        let last_status = if !state.online && !execution.status.is_terminal() {
            "已无活动执行；最后一次状态未确认"
        } else {
            execution_status(execution.status)
        };
        write!(
            text,
            "\n最近执行：{} ({})",
            last_status, execution.execution_id
        )
        .unwrap();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spaced_commands_and_preserves_session_names() {
        assert_eq!(
            parse("/session  list 10").unwrap().unwrap(),
            Query::List(10)
        );
        assert_eq!(parse("/session list").unwrap().unwrap(), Query::List(10));
        assert_eq!(
            parse("/session state 发布 排查").unwrap().unwrap(),
            Query::State("发布 排查".into())
        );
        for invalid in [
            "/session list 101",
            "/session list 0",
            "/session list x",
            "/session state",
        ] {
            assert!(parse(invalid).unwrap().is_err());
        }
        assert!(parse("/session history").is_none());
    }
}
