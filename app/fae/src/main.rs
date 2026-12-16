use fae::app;
use fae::app::args::{Command, LarkArgs, LarkCommand};

const LARK_WORKER_STACK_SIZE: usize = 4 * 1024 * 1024;

fn worker_stack_size(command: Option<&Command>) -> Option<usize> {
    // The background launcher also runs the gateway with --foreground in its child process.
    match command {
        Some(Command::Lark(LarkArgs {
            command: LarkCommand::Start { foreground: true },
        })) => Some(LARK_WORKER_STACK_SIZE),
        _ => None,
    }
}

fn runtime(command: Option<&Command>) -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if let Some(size) = worker_stack_size(command) {
        builder.thread_stack_size(size);
    }
    builder.build()
}

fn main() {
    let result = (|| {
        fae::server::lifecycle::prepare_process_signals()?;
        let cli = app::args::parse();
        runtime(cli.command.as_ref())?.block_on(app::run(cli))
    })();
    if let Err(error) = result {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn only_the_gateway_process_uses_the_larger_worker_stack() {
        for (args, expected) in [
            (&["lark", "start", "--foreground"][..], Some(4 << 20)),
            (&["lark", "start"][..], None),
            (&["lark", "status"][..], None),
            (&["lark", "check", "--online"][..], None),
            (&["server", "start"][..], None),
            (&["restart"][..], None),
            (&[][..], None),
        ] {
            let cli =
                app::args::Cli::try_parse_from(["fae"].into_iter().chain(args.iter().copied()))
                    .unwrap();
            assert_eq!(
                worker_stack_size(cli.command.as_ref()),
                expected,
                "{args:?}"
            );
        }
    }
}
