//! A local gateway for decision-model APIs.

mod flags;
mod logs;
mod manage;
mod serve;
mod service_command;

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use brout::golang::{path_error, quote};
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

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into()).collect();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => return failed(&format!("starting threads: {err}")),
    };
    let ended = runtime.block_on(run_until_signal(&args));
    // A name lookup that nobody waits for any more holds its thread until it
    // answers. The program ends without it.
    runtime.shutdown_background();
    match ended {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => failed(&err),
    }
}

fn failed(err: &str) -> ExitCode {
    complain(&format!("brout: {err}\n"));
    ExitCode::FAILURE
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
        complain(USAGE);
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
            complain(USAGE);
            return Err(format!("unknown command {}", quote(unknown)));
        }
    }
    Ok(())
}

/// Writes the output that a command is for to stdout. A reader that went away, such
/// as head, is not an error.
fn write_out(text: &str) -> Result<(), String> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(err) if err.kind() != io::ErrorKind::BrokenPipe => Err(path_error("write", Path::new("/dev/stdout"), &err)),
        _ => Ok(()),
    }
}

/// Writes a note about what brout did to stdout. What it did stands when nobody can
/// read the note.
fn print(text: &str) {
    let _ = write_out(text);
}

/// Writes to stderr. A full disk or a closed stderr must not stop what brout is
/// doing, and eprint! panics on both.
fn complain(text: &str) {
    let _ = io::stderr().write_all(text.as_bytes());
}
