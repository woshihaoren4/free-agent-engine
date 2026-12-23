use std::{ffi::OsString, path::PathBuf};

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "fae",
    version,
    about = "Codex-style terminal client for Free Agent Engine"
)]
pub struct Cli {
    #[arg(long, global = true, env = "FAE_HOST")]
    pub fae_home: Option<PathBuf>,

    /// Session workspace override (defaults to the current directory)
    #[arg(long, global = true)]
    pub workspace: Option<PathBuf>,

    #[arg(long, global = true, default_value = "auto")]
    pub color: ColorChoice,

    /// Keep terminal scrollback instead of using the alternate screen
    #[arg(long, global = true)]
    pub no_alt_screen: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install, inspect or uninstall plugins
    Plugin(PluginArgs),
    /// Restart the background service and the configured Feishu gateway
    Restart,
    /// Manage the Feishu agent gateway (never started by default)
    Lark(LarkArgs),
    /// Manage the background service for this FAE home
    Server(ServerArgs),
    /// Initialize an agent with all installed tools and skills
    Init(InitArgs),
    /// Remove the currently running fae executable
    Uninstall,
    /// Run a single-agent conversation
    Agent(AgentArgs),
    /// Run a workflow stored in FAE_HOME/workflows
    Workflow(WorkflowArgs),
    /// View a local image as plain text
    Img(ImgArgs),
}

#[derive(Debug, Args)]
pub struct ImgArgs {
    /// Local image path, absolute or relative to the current directory
    pub path: PathBuf,

    /// Preview a rectangle in original pixel coordinates
    #[arg(long, value_name = "X,Y,WIDTH,HEIGHT", value_parser = super::img::parse_region)]
    pub region: Option<fae_image::Rect>,

    /// Pixels per side of each preview block (auto-fit when omitted)
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub shrink: Option<u32>,
}

#[derive(Debug, Args)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub command: PluginCommand,
}

#[derive(Debug, Subcommand)]
pub enum PluginCommand {
    /// Copy a plugin file or directory into plugins; replace the same ID
    Install { source: PathBuf },
    /// Show one plugin, or all plugins when ID is omitted or '*'
    Show {
        #[arg(default_value = "*")]
        id: String,
    },
    /// Mark the plugin as uninstalled and keep its source files
    Uninstall { id: String },
}

#[derive(Debug, Args)]
pub struct LarkArgs {
    #[command(subcommand)]
    pub command: LarkCommand,
}
#[derive(Debug, Subcommand)]
pub enum LarkCommand {
    Init {
        #[arg(long)]
        force: bool,
    },
    Check {
        #[arg(long)]
        online: bool,
    },
    Show,
    Start {
        #[arg(long)]
        foreground: bool,
    },
    Status,
    Stop,
    /// Update the whitelist on disk and in the running gateway without restarting
    Whitelist {
        #[command(subcommand)]
        command: WhitelistCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum WhitelistCommand {
    /// Add open_ids; an unrestricted whitelist becomes restricted to these users
    Add {
        #[arg(required = true)]
        users: Vec<String>,
    },
    /// Remove open_ids from a restricted whitelist
    Remove {
        #[arg(required = true)]
        users: Vec<String>,
    },
    /// Replace the whitelist; no open_ids means deny everyone
    Set { users: Vec<String> },
    /// Apply user_id_whitelist from lark.config to the running gateway
    Reload,
}

impl From<WhitelistCommand> for crate::lark::whitelist::Update {
    fn from(command: WhitelistCommand) -> Self {
        match command {
            WhitelistCommand::Add { users } => Self::Add(users),
            WhitelistCommand::Remove { users } => Self::Remove(users),
            WhitelistCommand::Set { users } => Self::Set(users),
            WhitelistCommand::Reload => Self::Reload,
        }
    }
}

#[derive(Debug, Args)]
pub struct ServerArgs {
    #[command(subcommand)]
    pub command: ServerCommand,
}

#[derive(Debug, Subcommand)]
pub enum ServerCommand {
    /// Start the service and wait until it is ready
    Start {
        #[arg(long, default_value = "127.0.0.1")]
        address: std::net::IpAddr,
        #[arg(long, default_value_t = crate::protocol::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        #[arg(long, hide = true)]
        foreground: bool,
    },
    /// Stop the service and wait for cleanup
    Stop,
    /// Inspect the service without starting it
    Status,
    /// Show the service PID, listening address and other connection information
    Show,
}

#[derive(Debug, Clone, Args)]
pub struct InitArgs {
    /// Agent ID written to FAE_HOME/agents
    #[arg(long, default_value = "fae")]
    pub agent_id: String,

    /// Model used by the initialized agent
    #[arg(long, env = "FAE_DEFAULT_MODEL", default_value = "gpt-4o-mini")]
    pub model: String,

    /// Replace an existing agent config
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Clone, Args)]
pub struct AgentArgs {
    /// Agent ID loaded from FAE_HOME/agents
    #[arg(long, default_value = "fae")]
    pub agent_id: String,

    /// Remote TUI server, as ws(s)://host:port
    #[arg(long)]
    pub server: Option<String>,

    /// TUI token override (otherwise use FAE_TUI_TOKEN or the token file)
    #[arg(long, value_name = "TOKEN")]
    pub(crate) token: Option<crate::token::TokenArgument>,

    /// Select an existing session. Omit to open or create `default` in the TUI,
    /// or create a new session when passing a prompt.
    #[arg(long)]
    pub session_id: Option<String>,

    /// Explicit agent config path; requires --agent-prompt
    #[arg(long, requires = "agent_prompt")]
    pub agent_config: Option<PathBuf>,

    /// Explicit agent prompt path; requires --agent-config
    #[arg(long, requires = "agent_config")]
    pub agent_prompt: Option<PathBuf>,

    /// Optional first message; omit it to start at the prompt
    #[arg(value_name = "PROMPT", num_args = 0.., trailing_var_arg = true)]
    pub prompt: Vec<String>,
}

#[derive(Debug, Clone, Args)]
pub struct WorkflowArgs {
    /// Workflow ID loaded from <FAE_HOME>/workflows/<ID>.json
    pub id: String,

    /// JSON value, or @path to read JSON from a file
    #[arg(short, long, default_value = "{}")]
    pub input: String,

    /// Show workflow progress in the interactive terminal UI
    #[arg(long)]
    pub interactive: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ColorChoice {
    Auto,
    Always,
    Never,
}

impl ColorChoice {
    pub fn enabled(self) -> bool {
        match self {
            Self::Auto => std::env::var_os("NO_COLOR").is_none(),
            Self::Always => true,
            Self::Never => false,
        }
    }
}

pub fn parse() -> Cli {
    Cli::parse_from(with_default_agent(std::env::args_os()))
}

fn with_default_agent(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args: Vec<_> = args.into_iter().collect();
    let mut index = 1;
    let mut has_root_help = false;

    while index < args.len() {
        let value = args[index].to_string_lossy();
        match value.as_ref() {
            "init" | "uninstall" | "restart" | "plugin" | "agent" | "workflow" | "server"
            | "lark" | "img" => {
                return args;
            }
            "--fae-home" | "--workspace" | "--color" => index += 2,
            "--no-alt-screen" => index += 1,
            "--help" | "-h" | "--version" | "-V" => {
                has_root_help = true;
                break;
            }
            value
                if value.starts_with("--fae-home=")
                    || value.starts_with("--workspace=")
                    || value.starts_with("--color=") =>
            {
                index += 1;
            }
            _ => break,
        }
    }

    if !has_root_help {
        args.insert(1, OsString::from("agent"));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_commands_are_explicit_and_show_accepts_all() {
        for args in [
            vec!["fae", "plugin", "install", "demo.py"],
            vec!["fae", "plugin", "show"],
            vec!["fae", "plugin", "show", "*"],
            vec!["fae", "--fae-home", "/tmp/fae", "plugin", "show", "demo"],
            vec!["fae", "plugin", "uninstall", "demo"],
        ] {
            let cli =
                Cli::try_parse_from(with_default_agent(args.into_iter().map(Into::into))).unwrap();
            assert!(matches!(cli.command, Some(Command::Plugin(_))));
        }
        for args in [
            vec!["fae", "plugin", "demo"],
            vec!["fae", "plugin", "--show", "*"],
            vec!["fae", "plugin", "load", "demo"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
        let cli = Cli::try_parse_from(["fae", "plugin", "show"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Plugin(PluginArgs {
                command: PluginCommand::Show { id }
            })) if id == "*"
        ));
    }

    #[test]
    fn parses_restart_without_inserting_agent_mode() {
        for arguments in [
            vec!["fae", "restart"],
            vec!["fae", "--fae-home", "/tmp/fae", "restart"],
        ] {
            let cli =
                Cli::try_parse_from(with_default_agent(arguments.into_iter().map(Into::into)))
                    .unwrap();
            assert!(matches!(cli.command, Some(Command::Restart)));
        }
    }

    #[test]
    fn lark_commands_are_explicit_root_commands() {
        for command in ["init", "check", "show", "start", "status", "stop"] {
            let cli =
                Cli::try_parse_from(with_default_agent(["fae", "lark", command].map(Into::into)))
                    .unwrap();
            assert!(matches!(cli.command, Some(Command::Lark(_))));
        }
        let cli = Cli::try_parse_from(["fae", "lark", "check", "--online"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Lark(LarkArgs {
                command: LarkCommand::Check { online: true }
            }))
        ));
        for arguments in [
            vec!["fae", "lark", "whitelist", "add", "ou_alice", "ou_bob"],
            vec!["fae", "lark", "whitelist", "remove", "ou_alice"],
            vec!["fae", "lark", "whitelist", "set"],
            vec!["fae", "lark", "whitelist", "set", "ou_alice"],
            vec!["fae", "lark", "whitelist", "reload"],
        ] {
            let cli =
                Cli::try_parse_from(with_default_agent(arguments.into_iter().map(Into::into)))
                    .unwrap();
            assert!(matches!(
                cli.command,
                Some(Command::Lark(LarkArgs {
                    command: LarkCommand::Whitelist { .. }
                }))
            ));
        }
        for action in ["add", "remove"] {
            assert!(Cli::try_parse_from(["fae", "lark", "whitelist", action]).is_err());
        }
        assert!(Cli::try_parse_from(["fae", "lark", "whitelist", "allow-all"]).is_err());
    }

    #[test]
    fn parses_server_commands_and_rejects_invalid_bind_parameters() {
        let cli = Cli::try_parse_from(["fae", "server", "start"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Server(ServerArgs {
                command: ServerCommand::Start {
                    port: 6666,
                    foreground: false,
                    ..
                }
            }))
        ));
        let cli = Cli::try_parse_from(with_default_agent(
            [
                "fae",
                "server",
                "start",
                "--address",
                "::1",
                "--port",
                "1666",
            ]
            .map(Into::into),
        ))
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Server(ServerArgs {
                command: ServerCommand::Start {
                    port: 1666,
                    foreground: false,
                    ..
                }
            }))
        ));
        for arguments in [
            vec!["fae", "server", "start", "--port", "0"],
            vec!["fae", "server", "start", "--port", "65536"],
            vec!["fae", "server", "start", "--address", "invalid"],
        ] {
            assert!(
                Cli::try_parse_from(with_default_agent(arguments.into_iter().map(Into::into)))
                    .is_err()
            );
        }
        for subcommand in ["stop", "status"] {
            assert!(matches!(
                Cli::try_parse_from(with_default_agent(
                    ["fae", "server", subcommand].map(Into::into)
                ))
                .unwrap()
                .command,
                Some(Command::Server(_))
            ));
        }
    }

    #[test]
    fn defaults_to_agent_mode() {
        let cli = Cli::try_parse_from(with_default_agent(
            ["fae", "review", "this"].map(Into::into),
        ))
        .unwrap();

        let Some(Command::Agent(agent)) = cli.command else {
            panic!("expected agent command");
        };
        assert_eq!(agent.prompt, ["review", "this"]);
        assert_eq!(agent.agent_id, "fae");
        assert_eq!(cli.workspace, None);
    }

    #[test]
    fn parses_workspace_before_default_agent_prompt() {
        let cli = Cli::try_parse_from(with_default_agent(
            ["fae", "--workspace", "~/project", "review"].map(Into::into),
        ))
        .unwrap();

        let Some(Command::Agent(agent)) = cli.command else {
            panic!("expected agent command");
        };
        assert_eq!(cli.workspace, Some(PathBuf::from("~/project")));
        assert_eq!(agent.prompt, ["review"]);
    }

    #[test]
    fn parses_agent_session_id_and_prompt() {
        let cli = Cli::try_parse_from(with_default_agent(
            [
                "fae",
                "agent",
                "--agent-id",
                "fae-coding",
                "--session-id",
                "issue-42",
                "你好",
            ]
            .map(Into::into),
        ))
        .unwrap();

        let Some(Command::Agent(agent)) = cli.command else {
            panic!("expected agent command");
        };
        assert_eq!(agent.agent_id, "fae-coding");
        assert_eq!(agent.session_id.as_deref(), Some("issue-42"));
        assert_eq!(agent.prompt, ["你好"]);
    }

    #[test]
    fn agent_without_prompt_selects_interactive_mode() {
        let cli =
            Cli::try_parse_from(with_default_agent(["fae", "agent"].map(Into::into))).unwrap();

        let Some(Command::Agent(agent)) = cli.command else {
            panic!("expected agent command");
        };
        assert!(agent.prompt.is_empty());
    }

    #[test]
    fn parses_workflow_input() {
        let cli = Cli::try_parse_from(with_default_agent(
            [
                "fae",
                "--color",
                "never",
                "workflow",
                "release",
                "--input",
                r#"{"tag":"v1"}"#,
            ]
            .map(Into::into),
        ))
        .unwrap();

        let Some(Command::Workflow(args)) = cli.command else {
            panic!("expected workflow command");
        };
        assert_eq!(args.id, "release");
        assert_eq!(args.input, r#"{"tag":"v1"}"#);
        assert!(!args.interactive);
    }

    #[test]
    fn parses_interactive_workflow_mode() {
        let cli = Cli::try_parse_from(with_default_agent(
            ["fae", "workflow", "release", "--interactive"].map(Into::into),
        ))
        .unwrap();

        let Some(Command::Workflow(args)) = cli.command else {
            panic!("expected workflow command");
        };
        assert!(args.interactive);
    }

    #[test]
    fn parses_init_without_inserting_agent_mode() {
        let cli = Cli::try_parse_from(with_default_agent(["fae", "init"].map(Into::into))).unwrap();

        let Some(Command::Init(args)) = cli.command else {
            panic!("expected init command");
        };
        assert_eq!(args.agent_id, "fae");
        assert!(!args.model.is_empty());
        assert!(!args.force);
    }

    #[test]
    fn parses_uninstall_without_inserting_agent_mode() {
        let cli =
            Cli::try_parse_from(with_default_agent(["fae", "uninstall"].map(Into::into))).unwrap();

        assert!(matches!(cli.command, Some(Command::Uninstall)));
    }
}
