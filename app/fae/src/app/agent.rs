use super::{
    agent_history::{DEFAULT_LIMIT, History},
    args::{AgentArgs, ColorChoice},
    client::{Client, Connection, ResponseError, outcome_result, text_content},
    paths,
};
use crate::{
    protocol::ServerConfig,
    session_command,
    tui::{Mode, PromptAction, TerminalUi, UiAction},
};
use fae_agent::{ExecutionId, ExecutionOptions, PlanTarget, SessionId, protocol::*};
use std::path::{Path, PathBuf};
use std::time::Duration;

const METRICS_TIMEOUT: Duration = Duration::from_secs(2);

fn prompt(
    text: String,
    images: Vec<String>,
    remote: bool,
) -> anyhow::Result<(Content, ExecutionOptions)> {
    let (text, mode) = match session_command::mode_request(&text).transpose()? {
        Some((mode, request)) => (request.to_owned(), Some(mode)),
        None => (text, None),
    };
    let mut content = text_content(text);
    for image in images {
        anyhow::ensure!(
            !remote
                || ["https://", "http://", "data:"]
                    .iter()
                    .any(|prefix| image.starts_with(prefix)),
            "Remote TUI cannot attach local files; use an image URL or data URI"
        );
        let uri = paths::attachment(&image)?;
        content.push(ContentBlock::Resource {
            resource: ResourceRef {
                uri,
                media_type: "image/*".into(),
                name: None,
            },
        });
    }
    Ok((content, ExecutionOptions { mode }))
}
async fn definition(home: &Path, args: &AgentArgs) -> anyhow::Result<String> {
    let (Some(config), Some(prompt)) = (&args.agent_config, &args.agent_prompt) else {
        return Ok(args.agent_id.clone());
    };
    let source = fae_agent::SingleAgentSource::Paths {
        config: paths::absolute(config.clone())?.canonicalize()?,
        prompt: paths::absolute(prompt.clone())?.canonicalize()?,
    };
    let builder = fae_agent::SingleAgentPlanBuilder::with_home_dir(home);
    let (config, prompt) = builder.load_config(&source).await?;
    let id = config.agent.name.clone();
    let dir = home.join("agents");
    tokio::fs::create_dir_all(&dir).await?;
    let config_path = dir.join(format!("{id}_config.json"));
    let prompt_path = dir.join(format!("{id}_prompt.txt"));
    if config_path.exists() || prompt_path.exists() {
        let (installed, installed_prompt) = builder
            .load_config(&fae_agent::SingleAgentSource::AgentId(id.clone()))
            .await?;
        anyhow::ensure!(
            serde_json::to_value(installed)? == serde_json::to_value(&config)?
                && installed_prompt == prompt,
            "Definition {id} already exists with different content; choose another Agent name"
        );
    } else {
        crate::server::lifecycle::atomic_write(
            &config_path,
            &serde_json::to_vec_pretty(&config)?,
            true,
        )?;
        crate::server::lifecycle::atomic_write(&prompt_path, prompt.as_bytes(), true)?;
    }
    Ok(id)
}
async fn start(
    client: &mut Client,
    input: Content,
    options: ExecutionOptions,
) -> anyhow::Result<ExecutionId> {
    let ResponsePayload::SessionExecutionStart(accepted) = client
        .request(RequestPayload::SessionExecutionStart(
            ExecutionStartRequest {
                input,
                target: None,
                workspace: None,
                options: Some(options),
            },
        ))
        .await?
    else {
        anyhow::bail!("Expected execution acceptance");
    };
    Ok(accepted.execution_id)
}

fn history_path(home: &Path, client: &Client) -> anyhow::Result<PathBuf> {
    let PlanTarget::Agent { agent_id } = &client.info.session_config.target else {
        anyhow::bail!("Expected an Agent session");
    };
    Ok(
        fae_engine::SessionRuntime::with_host_dir(home).session_path(
            agent_id,
            client.info.user_info.user_id.as_str(),
            client.sid(),
        )?,
    )
}

async fn load_history(
    ui: &mut TerminalUi,
    client: &mut Client,
    home: Option<&Path>,
    cursor: &mut History,
    limit: usize,
    reveal: bool,
) -> anyhow::Result<bool> {
    let path = home.map(|home| history_path(home, client)).transpose()?;
    let messages = cursor.load(client, path, limit).await?;
    if messages.is_empty() {
        return Ok(false);
    }
    ui.prepend_history(messages, reveal);
    Ok(true)
}

fn history_limit(argument: &str) -> anyhow::Result<usize> {
    let argument = argument.trim();
    if argument.is_empty() {
        return Ok(DEFAULT_LIMIT);
    }
    argument
        .parse::<usize>()
        .ok()
        .filter(|&limit| limit > 0)
        .ok_or_else(|| anyhow::anyhow!("Usage: /session history [positive number]"))
}

fn session_new_argument(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("/session new")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

pub(super) async fn run_once(
    args: AgentArgs,
    home: &Path,
    config: &ServerConfig,
    workspace: PathBuf,
) -> anyhow::Result<()> {
    let id = definition(home, &args).await?;
    let create = create_session(id, Some(workspace.to_string_lossy().into_owned()));
    let mut client = Client::open(home, config, create, args.session_id, None, None).await?;
    let (input, options) = prompt(args.prompt.join(" "), vec![], false)?;
    start(&mut client, input, options).await?;
    super::output::stream(&mut client, false).await
}

fn create_session(id: String, workspace: Option<String>) -> SessionCreateRequest {
    SessionCreateRequest {
        session_id: None,
        name: String::new(),
        target: PlanTarget::Agent { agent_id: id },
        workspace,
        options: Default::default(),
        channels: vec![],
    }
}

pub(super) async fn run_tui(
    args: AgentArgs,
    home: Option<&Path>,
    connection: Connection,
    workspace: Option<String>,
    color: ColorChoice,
    no_alt_screen: bool,
) -> anyhow::Result<()> {
    let remote = connection.remote_origin().is_some();
    let (id, model_label) = if let Some(home) = home {
        let id = definition(home, &args).await?;
        let (config, _) = fae_agent::SingleAgentPlanBuilder::with_home_dir(home)
            .load_config(&fae_agent::SingleAgentSource::AgentId(id.clone()))
            .await?;
        (id, config.model.model)
    } else {
        (
            args.agent_id.clone(),
            connection.remote_origin().unwrap_or_default().to_owned(),
        )
    };
    let create = create_session(id.clone(), workspace);
    let tui_default = args.session_id.is_none();
    let mut client =
        Client::open_tui(&connection, create.clone(), args.session_id, tui_default).await?;
    let mut ui = TerminalUi::new(
        Mode::Agent,
        &id,
        Some(client.info.user_info.user_id.to_string()),
        model_label,
        client.sid(),
        color.enabled(),
        no_alt_screen,
    )?;
    let mut history = History::new(remote);
    if let Err(error) = load_history(
        &mut ui,
        &mut client,
        home,
        &mut history,
        DEFAULT_LIMIT,
        false,
    )
    .await
    {
        ui.push_error(format!("Could not load conversation history: {error:#}"));
    }
    restore_latest_metrics(&mut ui, &mut client).await;
    loop {
        if client.active().is_some() {
            match run_round(&mut ui, &mut client, Some((&connection, &id))).await {
                Ok(false) => return Ok(()),
                Ok(true) => {}
                Err(error) if remote && session_expired(&error) => return Err(error),
                Err(error) => ui.push_error(format!("{error:#}")),
            }
        }
        let PromptAction::Submit { text, images } = ui.prompt().await? else {
            let _ = client.close().await;
            return Ok(());
        };
        if let Some(query) = session_command::parse(&text) {
            show_session_query(&mut ui, query, &connection, &id).await;
            continue;
        }
        if !matches!(text.as_str(), "/exit" | "/quit") {
            if let Err(error) = client.ready_for_tui_request().await {
                if session_expired(&error) {
                    return Err(error);
                }
                ui.push_error(format!("{error:#}"));
                continue;
            }
        }
        let new_session = session_new_argument(&text);
        match text.as_str() {
            "/exit" | "/quit" => { let _ = client.close().await; return Ok(()); }
            "/clear" => {
                ui.clear_transcript();
                let reset = async {
                    let path = home.map(|home| history_path(home, &client)).transpose()?;
                    history.clear(&mut client, path).await
                }.await;
                match reset {
                    Ok(()) => {}
                    Err(error) => ui.push_error(format!("Could not reset conversation history position: {error:#}")),
                }
            }
            "/stop" => { let active = client.active(); if let Err(error) = client.stop_round(active).await { ui.push_error(format!("{error:#}")); } }
            "/help" | "/session -h" | "/session --help" => ui.push_help(
                "/status  show session state\n/plan <message>  write a plan for review\n/todo <message>  plan and execute\n/session new [<id>]  open or create by ID; omit the ID for a random session\n/session id=<id>  select an existing session\n/session list [N]  list recently used sessions (default: 10)\n/session state <name or ID>  show session state and configuration\n/session history [N]  load N older messages (default: 10)\n/session clean, /clean  delete current session data and start fresh\n/clear  clear display\n/steer <message>  supplement a running agent\n/stop  stop the execution\n/exit  leave"),
            "/status" => match client.request(RequestPayload::SessionGet(Empty {})).await {
                Ok(status) => ui.push_system(serde_json::to_string_pretty(&status)?), Err(error) => ui.push_error(format!("{error:#}")),
            },
            "/clean" | "/session clean" => match client.request(RequestPayload::SessionClean(Empty {})).await {
                Ok(_) => {
                    ui.clear_session_display();
                    history.reset_empty();
                    client = Client::open_tui(&connection, create.clone(), None, client.sid() == "default").await
                        .map_err(|error| anyhow::anyhow!("Session was cleaned, but could not open a fresh session: {error:#}"))?;
                    ui.set_subject(client.sid());
                    ui.push_notice(format!("Session cleaned. Current session: {}", client.sid()));
                }
                Err(error) => ui.push_error(format!("{error:#}")),
            },
            value if new_session.is_some() || value.starts_with("/session id=") => {
                let open = async {
                    let mut create = create.clone();
                    let existing = match new_session {
                        Some("") => None,
                        Some(id) => {
                            // An ID in the create payload opens or creates; a lookup ID only opens.
                            create.session_id = Some(SessionId::new(id)?);
                            None
                        }
                        None => Some(value.trim_start_matches("/session id=").into()),
                    };
                    Client::open_tui(&connection, create, existing, false).await
                }.await;
                match open {
                    Ok(new) => {
                        let _ = client.close().await;
                        client = new;
                        ui.clear_transcript();
                        ui.set_subject(client.sid());
                        if new_session == Some("") {
                            history.reset_empty();
                        } else {
                            history = History::new(remote);
                            if let Err(error) = load_history(&mut ui, &mut client, home, &mut history, DEFAULT_LIMIT, false).await {
                                ui.push_error(format!("Could not load conversation history: {error:#}"));
                            }
                            restore_latest_metrics(&mut ui, &mut client).await;
                        }
                    }
                    Err(error) => ui.push_error(format!("{error:#}")),
                }
            }
            value if value.strip_prefix("/session history").is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace)) => {
                match history_limit(&value["/session history".len()..]) {
                    Ok(limit) => match load_history(&mut ui, &mut client, home, &mut history, limit, true).await {
                        Ok(true) => {}
                        Ok(false) => ui.push_notice("No older conversation messages"),
                        Err(error) => ui.push_error(format!("Could not load conversation history: {error:#}")),
                    }
                    Err(error) => ui.push_error(error.to_string()),
                }
            }
            value if value.starts_with('/') && session_command::mode_request(value).is_none() => ui.push_error("Unknown command. Use /help."),
            _ => {
                let result = async { let (input, options) = prompt(text.clone(), images, remote)?; start(&mut client, input, options).await }.await;
                match result { Ok(execution) => ui.push_user(&execution, text), Err(error) => ui.push_error(format!("{error:#}")) }
            }
        }
    }
}
async fn show_session_query(
    ui: &mut TerminalUi,
    query: anyhow::Result<session_command::Query>,
    connection: &Connection,
    agent_id: &str,
) {
    let result =
        async { session_command::Query::format(connection.query(query?.request(agent_id)).await?) }
            .await;
    match result {
        Ok(text) => ui.push_query_result(&text),
        Err(error) => ui.push_error(format!("{error:#}")),
    }
}

pub(super) async fn run_round(
    ui: &mut TerminalUi,
    client: &mut Client,
    agent: Option<(&Connection, &str)>,
) -> anyhow::Result<bool> {
    let can_steer = agent.is_some();
    let remote = agent.is_some_and(|(conn, _)| conn.remote_origin().is_some());
    let Some(execution) = client.active() else {
        return Ok(true);
    };
    let execution_id = ExecutionId::new(execution.clone())?;
    if can_steer && !ui.has_execution_input(&execution_id) {
        restore_invocations(ui, client, &execution_id).await;
    }
    let mut stopping = false;
    loop {
        if remote && client.active().as_deref() != Some(execution.as_str()) && !client.replaying() {
            recover_finished(ui, client, &execution_id, can_steer).await?;
            return Ok(true);
        }
        tokio::select! {
            action = ui.running_action(can_steer) => match action? {
                UiAction::Exit => return Ok(false),
                UiAction::Stop => {
                    let active = client.active();
                    match client.stop_round(active).await {
                        Ok(accepted) => stopping |= accepted,
                        Err(error) => ui.push_error(format!("{error:#}")),
                    }
                }
                UiAction::SessionQuery(text) => {
                    if let Some(((connection, id), query)) = agent.zip(session_command::parse(&text)) {
                        show_session_query(ui, query, connection, id).await;
                    }
                }
                UiAction::Steer(text) => {
                    if client.active().as_deref() == Some(execution.as_str()) {
                        match client.request(RequestPayload::SessionExecutionSteer(ExecutionSteerRequest { execution_id: execution_id.clone(), input: text_content(text.clone()) })).await {
                            Ok(_) => ui.push_steer(&execution_id, text), Err(error) => ui.push_error(format!("{error:#}")),
                        }
                    }
                }
            },
            event = client.next_connected() => {
                let event = match event {
                    Ok(event) => event,
                    Err(_) => {
                        match client.reattach().await {
                            Ok(()) if remote => {
                                if client.take_replay_gap() {
                                    ui.push_notice("Some output was missed while disconnected");
                                    restore_invocations(ui, client, &execution_id).await;
                                }
                                continue;
                            }
                            Ok(()) if client.active().as_deref() == Some(execution.as_str()) => {
                                if can_steer {
                                    restore_invocations(ui, client, &execution_id).await;
                                }
                                continue;
                            }
                            Ok(()) if can_steer => {
                                recover_finished(ui, client, &execution_id, true).await?;
                                return Ok(true);
                            }
                            Ok(()) => {}
                            Err(error) if session_expired(&error) && !remote => {
                                    ui.finish_execution();
                                    return Ok(false);
                                }
                            Err(error) => return Err(error),
                        }
                        ui.finish_execution();
                        return Ok(true);
                    }
                };
                match event.payload {
                    MessagePayload::Event(EventPayload::OutputDelta(delta)) => {
                        ui.apply_output_delta(&delta)?;
                    }
                    MessagePayload::Event(EventPayload::InvocationChanged(changed)) => {
                        ui.apply_invocation_changed(&changed);
                    }
                    MessagePayload::Event(EventPayload::ExecutionFinished(finished))
                        if finished.execution_id.as_str() == execution => {
                        ui.finish_execution();
                        if stopping && matches!(finished.outcome, fae_agent::ExecutionOutcome::Cancelled { .. }) {
                            ui.push_notice("Stopped");
                        } else {
                            match outcome_result(finished.outcome) {
                                Ok(result) if !can_steer => ui.workflow_result(&result),
                                Ok(_) => {}
                                Err(error) => ui.push_error(format!("{error:#}")),
                            }
                        }
                        if can_steer {
                            ui.refresh()?;
                            fetch_metrics(ui, client, &execution_id).await;
                        }
                        return Ok(true);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn session_expired(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ResponseError>()
        .is_some_and(|error| error.code == ResponseCode::NotFound)
}

async fn recover_finished(
    ui: &mut TerminalUi,
    client: &mut Client,
    execution_id: &ExecutionId,
    agent: bool,
) -> anyhow::Result<()> {
    let session = client.sid().to_owned();
    let result = if agent {
        tokio::time::timeout(METRICS_TIMEOUT, execution_get(client, execution_id))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result)
    } else {
        execution_get(client, execution_id).await
    };
    ui.finish_execution();
    if agent {
        update_metrics(ui, client, &session, execution_id, result.as_ref().ok());
    }
    if let Some(outcome) = result?.execution.and_then(|execution| execution.outcome) {
        match outcome_result(outcome) {
            Ok(serde_json::Value::String(text)) => ui.recover_agent_result(execution_id, text),
            Ok(value) => ui.recover_agent_result(execution_id, value.to_string()),
            Err(error) => ui.push_error(format!("{error:#}")),
        }
    }
    Ok(())
}

async fn execution_get(
    client: &mut Client,
    id: &ExecutionId,
) -> anyhow::Result<ExecutionGetResult> {
    match client
        .request(RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: Some(id.clone()),
            input_request_id: None,
        }))
        .await?
    {
        ResponsePayload::SessionExecutionGet(result) => Ok(result),
        _ => anyhow::bail!("Expected execution result"),
    }
}

async fn restore_latest_metrics(ui: &mut TerminalUi, client: &mut Client) {
    if let Some(id) = client
        .info
        .context
        .latest_execution
        .as_ref()
        .filter(|execution| execution.status.is_terminal())
        .map(|execution| execution.execution_id.clone())
    {
        fetch_metrics(ui, client, &id).await;
    }
}

async fn fetch_metrics(ui: &mut TerminalUi, client: &mut Client, id: &ExecutionId) {
    let session = client.sid().to_owned();
    let result = tokio::time::timeout(METRICS_TIMEOUT, execution_get(client, id))
        .await
        .ok()
        .and_then(Result::ok);
    update_metrics(ui, client, &session, id, result.as_ref());
}

fn update_metrics(
    ui: &mut TerminalUi,
    client: &Client,
    session: &str,
    id: &ExecutionId,
    result: Option<&ExecutionGetResult>,
) {
    if client.sid() != session || client.active().is_some_and(|active| active != id.as_str()) {
        return;
    }
    let metrics = match result {
        Some(result)
            if result.execution.as_ref().is_some_and(|execution| {
                &execution.execution_id == id && execution.status.is_terminal()
            }) =>
        {
            result.metrics.clone().unwrap_or_default()
        }
        None => ExecutionMetrics::default(),
        _ => return,
    };
    ui.set_turn_metrics(session, metrics);
}

async fn restore_invocations(ui: &mut TerminalUi, client: &mut Client, execution_id: &ExecutionId) {
    if let Ok(Ok(ResponsePayload::SessionExecutionGet(result))) = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.request(RequestPayload::SessionExecutionGet(ExecutionGetRequest {
            execution_id: Some(execution_id.clone()),
            input_request_id: None,
        })),
    )
    .await
        && let Some(execution) = result.execution
    {
        for invocation in execution.invocations {
            ui.apply_invocation_changed(&InvocationChanged {
                execution_id: execution_id.clone(),
                invocation,
            });
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use fae_agent::AgentMode;

    #[test]
    fn parses_optional_session_new_id_without_matching_other_commands() {
        assert_eq!(session_new_argument("/session new"), Some(""));
        assert_eq!(session_new_argument("/session new \t "), Some(""));
        assert_eq!(
            session_new_argument("/session new\t review-42  "),
            Some("review-42")
        );
        assert_eq!(
            session_new_argument("/session new review 42"),
            Some("review 42")
        );
        assert_eq!(session_new_argument("/session newest"), None);
        assert_eq!(session_new_argument("/session id=review-42"), None);
    }

    #[test]
    fn parses_plan_prompt_and_keeps_ordinary_input_ordinary() {
        let (input, options) = prompt("/plan\treview retries".into(), vec![], false).unwrap();
        assert_eq!(input, text_content("review retries"));
        assert_eq!(options.mode, Some(AgentMode::Plan));
        assert!(prompt("/plan".into(), vec![], false).is_err());
        assert_eq!(
            prompt("开始工作".into(), vec![], false).unwrap().1.mode,
            None
        );
    }
    #[test]
    fn parses_todo_prompt_and_rejects_empty_requirement() {
        let (input, options) = prompt("/todo   implement retries  ".into(), vec![], false).unwrap();
        assert_eq!(input, text_content("implement retries"));
        assert_eq!(options.mode, Some(AgentMode::Todo));
        assert!(prompt("/todo  ".into(), vec![], false).is_err());
        assert!(
            prompt("explain retries".into(), vec![], false)
                .unwrap()
                .1
                .mode
                .is_none()
        );
    }
}
