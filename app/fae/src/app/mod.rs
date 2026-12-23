mod agent;
mod agent_history;
pub mod args;
pub mod client;
pub mod daemon;
mod img;
mod output;
pub mod paths;
mod plugin;
mod restart;
mod workflow;

use args::{Cli, Command, ServerCommand};
use fae_agent::protocol::{
    Empty, InitializeRequest, InitializeResult, RequestPayload, ResponsePayload,
};

pub async fn run(cli: Cli) -> anyhow::Result<()> {
    if let Some(Command::Img(args)) = cli.command {
        return img::run(args);
    }
    if let Some(Command::Agent(args)) = &cli.command {
        if let Some(server) = &args.server {
            anyhow::ensure!(
                args.agent_config.is_none()
                    && args.agent_prompt.is_none()
                    && args.prompt.is_empty(),
                "--server is only available for the interactive TUI with a remote --agent-id"
            );
            let token = crate::token::TokenSource::tui(args.token.clone(), || {
                paths::absolute(cli.fae_home.unwrap_or_else(fae_engine::default_fae_host))
            })?;
            let connection = client::Connection::remote(server, token)?;
            let workspace = cli
                .workspace
                .map(|path| {
                    path.into_os_string()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("Remote --workspace must be a Unicode path"))
                })
                .transpose()?;
            return agent::run_tui(
                args.clone(),
                None,
                connection,
                workspace,
                cli.color,
                cli.no_alt_screen,
            )
            .await;
        }
    }
    let home = paths::home(cli.fae_home)?;
    match cli.command {
        Some(Command::Plugin(args)) => plugin::run(&home, args).await,
        Some(Command::Restart) => restart::run(&home).await,
        Some(Command::Lark(args)) => {
            use args::LarkCommand;
            if let Some(workspace) = &cli.workspace
                && !matches!(
                    args.command,
                    LarkCommand::Init { .. }
                        | LarkCommand::Stop
                        | LarkCommand::Status
                        | LarkCommand::Whitelist { .. }
                )
            {
                let config = crate::lark::config::Config::load(&home)?;
                anyhow::ensure!(
                    paths::workspace(workspace.clone())? == config.workspace,
                    "--workspace conflicts with lark.config workspace"
                );
            }
            match args.command {
                LarkCommand::Init { force } => {
                    crate::lark::config::Config::init(
                        &home,
                        paths::workspace(
                            cli.workspace
                                .unwrap_or_else(crate::lark::config::default_workspace),
                        )?,
                        force,
                    )?;
                    println!(
                        "Created {}. Fill in credentials and run fae lark check.",
                        home.join("lark.config").display()
                    );
                }
                LarkCommand::Check { online } => {
                    let config = crate::lark::config::Config::load(&home)?;
                    config.check_agent(&home).await?;
                    if online {
                        crate::lark::check_online(config).await?;
                    }
                    println!(
                        "Lark configuration valid{}",
                        if online {
                            "; bot authentication verified"
                        } else {
                            ""
                        }
                    );
                }
                LarkCommand::Show => println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &crate::lark::config::Config::load(&home)?.redacted()
                    )?
                ),
                LarkCommand::Start { foreground: true } => return crate::lark::run(home).await,
                LarkCommand::Start { foreground: false } => {
                    println!("{}", crate::lark::lifecycle::start(&home).await?)
                }
                LarkCommand::Status => match crate::lark::lifecycle::status(&home).await? {
                    Some(status) => println!("{}", serde_json::to_string_pretty(&status)?),
                    None => println!("Lark gateway not running"),
                },
                LarkCommand::Whitelist { command } => println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &crate::lark::lifecycle::update_whitelist(&home, command.into()).await?
                    )?
                ),
                LarkCommand::Stop => println!(
                    "{}",
                    if crate::lark::lifecycle::stop(&home).await? {
                        "Lark gateway stopped"
                    } else {
                        "Lark gateway not running"
                    }
                ),
            }
            Ok(())
        }
        Some(Command::Server(args)) => match args.command {
            ServerCommand::Start {
                address,
                port,
                foreground: true,
            } => crate::server::run(home, address, port).await,
            ServerCommand::Start {
                address,
                port,
                foreground: false,
            } => {
                let config = daemon::start(&home, address, port, true).await?;
                println!(
                    "Service running: PID {} {}:{}\nConfig: {}",
                    config.pid,
                    config.address,
                    config.port,
                    home.join("server.config").display()
                );
                Ok(())
            }
            ServerCommand::Stop => {
                println!(
                    "{}",
                    if daemon::stop(&home).await? {
                        "Service stopped"
                    } else {
                        "Service not running"
                    }
                );
                Ok(())
            }
            ServerCommand::Status => {
                if let Some(config) = daemon::discover(&home).await? {
                    println!(
                        "PID {} {}:{} version {}\nConfig: {}",
                        config.pid,
                        config.address,
                        config.port,
                        config.app_version,
                        home.join("server.config").display()
                    );
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &client::control(
                                &home,
                                &config,
                                RequestPayload::EngineStatus(Empty {})
                            )
                            .await?
                        )?
                    );
                } else {
                    println!("Service not running");
                }
                Ok(())
            }
            ServerCommand::Show => {
                if let Some(config) = daemon::discover(&home).await? {
                    println!(
                        "PID: {}\nAddress: {}\nPort: {}\nVersion: {}\nProtocol: {}\nStarted: {}\nInstance: {}\nExecutable: {}\nConfig: {}",
                        config.pid,
                        config.address,
                        config.port,
                        config.app_version,
                        config.protocol_version,
                        config.started_at,
                        config.instance_id,
                        config.executable.display(),
                        home.join("server.config").display()
                    );
                } else {
                    println!("Service not running");
                }
                Ok(())
            }
        },
        Some(Command::Uninstall) => {
            daemon::stop(&home).await?;
            let executable = std::env::current_exe()?;
            tokio::fs::remove_file(&executable).await?;
            println!("Removed {}.", executable.display());
            Ok(())
        }
        Some(Command::Init(args)) => {
            let config = daemon::ensure(&home).await?;
            let response = client::control(
                &home,
                &config,
                RequestPayload::EngineInitialize(InitializeRequest {
                    agent_id: args.agent_id.clone(),
                    model: args.model,
                    force: args.force,
                }),
            )
            .await?;
            let ResponsePayload::EngineInitialize(InitializeResult {
                config_path,
                skill_count,
            }) = response
            else {
                anyhow::bail!("Unexpected init response");
            };
            println!(
                "Initialized agent `{}`.\nConfig: {}\nEnabled {} tools and {} installed skills.",
                args.agent_id,
                config_path,
                fae_engine::DEFAULT_TOOL_NAMES.len(),
                skill_count
            );
            Ok(())
        }
        Some(Command::Agent(args)) => {
            anyhow::ensure!(
                args.prompt.is_empty() || args.token.is_none(),
                "--token is only available for the interactive TUI"
            );
            let config = daemon::ensure(&home).await?;
            let workspace = paths::workspace(cli.workspace.unwrap_or_else(|| ".".into()))?;
            if args.prompt.is_empty() {
                let token =
                    crate::token::TokenSource::tui(args.token.clone(), || Ok(home.clone()))?;
                let connection = client::Connection::local_tui(&home, &config, token);
                agent::run_tui(
                    args,
                    Some(&home),
                    connection,
                    Some(workspace.to_string_lossy().into_owned()),
                    cli.color,
                    cli.no_alt_screen,
                )
                .await
            } else {
                agent::run_once(args, &home, &config, workspace).await
            }
        }
        Some(Command::Workflow(args)) => {
            let config = daemon::ensure(&home).await?;
            workflow::run(
                args,
                &home,
                &config,
                paths::workspace(cli.workspace.unwrap_or_else(|| ".".into()))?,
                cli.color,
                cli.no_alt_screen,
            )
            .await
        }
        Some(Command::Img(_)) => unreachable!("image commands are handled before loading FAE home"),
        None => unreachable!("default agent command is inserted before parsing"),
    }
}
