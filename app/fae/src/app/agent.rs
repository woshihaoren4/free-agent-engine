use super::{
    agent_history::{DEFAULT_LIMIT, HistoryCursor},
    args::{AgentArgs, ColorChoice},
    client::{Client, ResponseError, outcome_result, text_content},
    paths,
};
use crate::{
    protocol::ServerConfig,
    session_command,
    tui::{Mode, PromptAction, TerminalUi, UiAction},
};
use fae_agent::{ExecutionId, ExecutionOptions, PlanTarget, protocol::*};
use std::path::{Path, PathBuf};

fn prompt(text: String, images: Vec<String>) -> anyhow::Result<(Content, ExecutionOptions)> {
    let (text, mode) = match session_command::mode_request(&text).transpose()? {
        Some((mode, request)) => (request.to_owned(), Some(mode)),
        None => (text, None),
    };
    let mut content = text_content(text);
    for image in images {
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
) -> anyhow::Result<()> {
    client
        .request(RequestPayload::SessionExecutionStart(
            ExecutionStartRequest {
                input,
                target: None,
                workspace: None,
                options: Some(options),
            },
        ))
        .await?;
    Ok(())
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
    client: &Client,
    home: &Path,
    cursor: &mut HistoryCursor,
    limit: usize,
    reveal: bool,
) -> anyhow::Result<bool> {
    let messages = cursor.load(history_path(home, client)?, limit).await?;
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

pub async fn run(
    args: AgentArgs,
    home: &Path,
    config: &ServerConfig,
    workspace: PathBuf,
    color: ColorChoice,
    no_alt_screen: bool,
) -> anyhow::Result<()> {
    let id = definition(home, &args).await?;
    let create = SessionCreateRequest {
        name: String::new(),
        target: PlanTarget::Agent {
            agent_id: id.clone(),
        },
        workspace: Some(workspace.to_string_lossy().into()),
        options: Default::default(),
        channels: vec![],
    };
    if !args.prompt.is_empty() {
        let mut client = Client::open(home, config, create, args.session_id, None, None).await?;
        let (input, options) = prompt(args.prompt.join(" "), vec![])?;
        start(&mut client, input, options).await?;
        return super::output::stream(&mut client, false).await;
    }
    let (agent_config, _) = fae_agent::SingleAgentPlanBuilder::with_home_dir(home)
        .load_config(&fae_agent::SingleAgentSource::AgentId(id.clone()))
        .await?;
    let mut client = if let Some(session_id) = args.session_id {
        Client::open(home, config, create.clone(), Some(session_id), None, None).await?
    } else {
        Client::open_tui_default(home, config, create.clone()).await?
    };
    let mut ui = TerminalUi::new(
        Mode::Agent,
        &id,
        Some(client.info.user_info.user_id.to_string()),
        agent_config.model.model,
        client.sid(),
        color.enabled(),
        no_alt_screen,
    )?;
    let mut history = HistoryCursor::default();
    if let Err(error) =
        load_history(&mut ui, &client, home, &mut history, DEFAULT_LIMIT, false).await
    {
        ui.push_error(format!("Could not load conversation history: {error:#}"));
    }
    loop {
        if client.active().is_some() {
            match run_round(&mut ui, &mut client, Some((home, config, &id))).await {
                Ok(false) => return Ok(()),
                Ok(true) => {}
                Err(error) => ui.push_error(format!("{error:#}")),
            }
        }
        let PromptAction::Submit { text, images } = ui.prompt().await? else {
            let _ = client.close().await;
            return Ok(());
        };
        if let Some(query) = session_command::parse(&text) {
            show_session_query(&mut ui, query, home, config, &id).await;
            continue;
        }
        match text.as_str() {
            "/exit" | "/quit" => { let _ = client.close().await; return Ok(()); }
            "/clear" => {
                ui.clear_transcript();
                let reset = async { Ok::<_, anyhow::Error>(
                    HistoryCursor::at_end(&history_path(home, &client)?).await?
                ) }.await;
                match reset {
                    Ok(cursor) => history = cursor,
                    Err(error) => ui.push_error(format!("Could not reset conversation history position: {error:#}")),
                }
            }
            "/stop" => { let active = client.active(); if let Err(error) = client.stop_round(active).await { ui.push_error(format!("{error:#}")); } }
            "/help" | "/session -h" | "/session --help" => ui.push_help(
                "/status  show session state\n/plan <message>  write a plan for review\n/todo <message>  plan and execute\n/session new  create a session\n/session id=<id>  select an existing session\n/session list [N]  list recently used sessions (default: 10)\n/session state <name or ID>  show session state and configuration\n/session history [N]  load N older messages (default: 10)\n/session clean, /clean  delete current session data and start fresh\n/clear  clear display\n/steer <message>  supplement a running agent\n/stop  stop the execution\n/exit  leave"),
            "/status" => match client.request(RequestPayload::SessionGet(Empty {})).await {
                Ok(status) => ui.push_system(serde_json::to_string_pretty(&status)?), Err(error) => ui.push_error(format!("{error:#}")),
            },
            "/clean" | "/session clean" => match client.request(RequestPayload::SessionClean(Empty {})).await {
                Ok(_) => {
                    ui.clear_session_display();
                    history = HistoryCursor::at_start();
                    client = if client.sid() == "default" {
                        Client::open_tui_default(home, config, create.clone()).await
                    } else {
                        Client::open(home, config, create.clone(), None, None, None).await
                    }.map_err(|error| anyhow::anyhow!("Session was cleaned, but could not open a fresh session: {error:#}"))?;
                    ui.set_subject(client.sid());
                    ui.push_notice(format!("Session cleaned. Current session: {}", client.sid()));
                }
                Err(error) => ui.push_error(format!("{error:#}")),
            },
            "/session new" => {
                match Client::open(home, config, create.clone(), None, None, None).await {
                    Ok(new) => { let _ = client.close().await; client = new; ui.clear_transcript(); history = HistoryCursor::at_start(); ui.set_subject(client.sid()); }
                    Err(error) => ui.push_error(format!("{error:#}")),
                }
            }
            value if value.starts_with("/session id=") => {
                let id = value.trim_start_matches("/session id=");
                match Client::open(home, config, create.clone(), Some(id.into()), None, None).await {
                    Ok(new) => {
                        let _ = client.close().await;
                        client = new;
                        ui.clear_transcript();
                        ui.set_subject(client.sid());
                        history = HistoryCursor::default();
                        if let Err(error) = load_history(&mut ui, &client, home, &mut history, DEFAULT_LIMIT, false).await {
                            ui.push_error(format!("Could not load conversation history: {error:#}"));
                        }
                    }
                    Err(error) => ui.push_error(format!("{error:#}")),
                }
            }
            value if value.strip_prefix("/session history").is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace)) => {
                match history_limit(&value["/session history".len()..]) {
                    Ok(limit) => match load_history(&mut ui, &client, home, &mut history, limit, true).await {
                        Ok(true) => {}
                        Ok(false) => ui.push_notice("No older conversation messages"),
                        Err(error) => ui.push_error(format!("Could not load conversation history: {error:#}")),
                    }
                    Err(error) => ui.push_error(error.to_string()),
                }
            }
            value if value.starts_with('/') && session_command::mode_request(value).is_none() => ui.push_error("Unknown command. Use /help."),
            _ => {
                let result = async { let (input, options) = prompt(text.clone(), images)?; start(&mut client, input, options).await }.await;
                match result { Ok(()) => ui.push_user(text), Err(error) => ui.push_error(format!("{error:#}")) }
            }
        }
    }
}
async fn show_session_query(
    ui: &mut TerminalUi,
    query: anyhow::Result<session_command::Query>,
    home: &Path,
    config: &ServerConfig,
    agent_id: &str,
) {
    let result = async { query?.run(home, config, None, agent_id).await }.await;
    match result {
        Ok(text) => ui.push_query_result(&text),
        Err(error) => ui.push_error(format!("{error:#}")),
    }
}

pub async fn run_round(
    ui: &mut TerminalUi,
    client: &mut Client,
    agent: Option<(&Path, &ServerConfig, &str)>,
) -> anyhow::Result<bool> {
    let can_steer = agent.is_some();
    let Some(execution) = client.active() else {
        return Ok(true);
    };
    let mut stopping = false;
    loop {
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
                    if let Some(((home, config, id), query)) = agent.zip(session_command::parse(&text)) {
                        show_session_query(ui, query, home, config, id).await;
                    }
                }
                UiAction::Steer(text) => {
                    if let Some(active) = client.active() {
                        match client.request(RequestPayload::SessionExecutionSteer(ExecutionSteerRequest { execution_id: ExecutionId::new(active)?, input: text_content(text.clone()) })).await {
                            Ok(_) => ui.push_steer(text), Err(error) => ui.push_error(format!("{error:#}")),
                        }
                    }
                }
            },
            event = client.next_connected() => {
                let event = match event {
                    Ok(event) => event,
                    Err(_) => {
                        match client.reattach().await {
                            Ok(()) if client.active().as_deref() == Some(execution.as_str()) => continue,
                            Ok(()) => {}
                            Err(error) if error.downcast_ref::<ResponseError>()
                                .is_some_and(|error| error.code == ResponseCode::NotFound) => {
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
                            return Ok(true);
                        }
                        match outcome_result(finished.outcome) {
                            Ok(result) if !can_steer => ui.workflow_result(&result),
                            Ok(_) => {}
                            Err(error) => ui.push_error(format!("{error:#}")),
                        }
                        return Ok(true);
                    }
                    _ => {}
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use fae_agent::AgentMode;

    #[test]
    fn parses_plan_prompt_and_keeps_ordinary_input_ordinary() {
        let (input, options) = prompt("/plan\treview retries".into(), vec![]).unwrap();
        assert_eq!(input, text_content("review retries"));
        assert_eq!(options.mode, Some(AgentMode::Plan));
        assert!(prompt("/plan".into(), vec![]).is_err());
        assert_eq!(prompt("开始工作".into(), vec![]).unwrap().1.mode, None);
    }
    #[test]
    fn parses_todo_prompt_and_rejects_empty_requirement() {
        let (input, options) = prompt("/todo   implement retries  ".into(), vec![]).unwrap();
        assert_eq!(input, text_content("implement retries"));
        assert_eq!(options.mode, Some(AgentMode::Todo));
        assert!(prompt("/todo  ".into(), vec![]).is_err());
        assert!(
            prompt("explain retries".into(), vec![])
                .unwrap()
                .1
                .mode
                .is_none()
        );
    }
}
