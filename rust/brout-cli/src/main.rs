//! A local gateway for decision-model APIs.

mod flags;
mod logs;
mod manage;
mod serve;
mod service_command;

use std::io::{self, Write};
use std::process::ExitCode;

use brout::golang::quote;
use brout_cli::config;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

/// A release sets it when it builds.
const VERSION: &str = match option_env!("BROUT_VERSION") {
    Some(version) => version,
    None => "dev",
};

const USAGE: &str = "usage: brout <command> [flags]

commands:
  version               print the brout version
  serve                 run the gateway (POST /v1/systemone, GET /v1/models,
                        and the management API under /v1/config)
  reload [--url url]    make the running gateway read its config file again
  test <model id> [--url url]
                        send one small question to a model through the running
                        gateway
  logs [--limit n]      list the newest requests in the request log
  logs show <id>        print one request log entry
  replay <id> [--model <model id>]
                        send a logged request through the running gateway again
  service install [--config path]
                        install and load a macOS LaunchAgent
  service uninstall     stop the LaunchAgent and remove its plist
  service status        show whether it is loaded and its configured address
";

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into()).collect();
    match run_until_signal(&args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("brout: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Runs a command. An interrupt or a termination signal cancels its context, and
/// the command then ends in its own time.
async fn run_until_signal(args: &[String]) -> Result<(), String> {
    let ctx = CancellationToken::new();
    let listen = |kind| signal(kind).map_err(|err| format!("signal: {err}"));
    let (mut interrupt, mut terminate) = (listen(SignalKind::interrupt())?, listen(SignalKind::terminate())?);
    let mut command = std::pin::pin!(run(&ctx, args));
    tokio::select! {
        result = &mut command => return result,
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    ctx.cancel();
    command.await
}

async fn run(ctx: &CancellationToken, args: &[String]) -> Result<(), String> {
    let [command, args @ ..] = args else {
        eprint!("{USAGE}");
        return Err("no command".into());
    };
    match (command.as_str(), args) {
        ("version", _) => print(&format!("brout {VERSION}\n")),
        ("serve", args) => return serve::serve(ctx, args).await,
        ("logs", [show, args @ ..]) if show == "show" => return logs::show(args),
        ("logs", args) => return logs::logs(args),
        ("replay", args) => return logs::replay(ctx, args).await,
        ("reload", args) => return manage::reload(ctx, args).await,
        ("test", args) => return manage::test(ctx, args).await,
        ("service", args) => return service_command::command(ctx, args).await,
        ("help" | "-h" | "--help", _) => print(USAGE),
        (unknown, _) => {
            eprint!("{USAGE}");
            return Err(format!("unknown command {}", quote(unknown)));
        }
    }
    Ok(())
}

/// Writes to stdout. A reader that went away, such as head, is not an error.
fn print(text: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}
