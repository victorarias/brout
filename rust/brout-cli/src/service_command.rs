//! brout service: install, uninstall and status.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use brout::golang::{path_error, quote};
use brout_cli::service::{Agent, LABEL, Status};
use tokio_util::sync::CancellationToken;

use crate::flags::Flags;
use crate::serve::load_gateway;
use crate::{config, print};

pub async fn command(ctx: &CancellationToken, args: &[String]) -> Result<(), String> {
    let [command, args @ ..] = args else {
        return Err("usage: brout service install [--config path] | uninstall | status".into());
    };
    let name = format!("service {command}");
    let mut flags = match command.as_str() {
        "install" => Flags::new(&name),
        "status" | "uninstall" => Flags::none(&name),
        unknown => return Err(format!("unknown service command {}; use install, uninstall or status", quote(unknown))),
    };
    if !flags.parse(args)?.is_empty() {
        return Err(format!("{name} takes no arguments"));
    }
    let agent = Agent::new()?;
    match command.as_str() {
        "install" => install(ctx, &agent, &flags.config()).await,
        "uninstall" => {
            agent.uninstall(ctx).await?;
            print(&format!("uninstalled {}\n", agent.path.display()));
            Ok(())
        }
        _ => status(ctx, &agent).await,
    }
}

async fn install(ctx: &CancellationToken, agent: &Agent, path: &Path) -> Result<(), String> {
    // launchd does not inherit the shell's environment, so the check resolves no
    // api_key_env or headers_env.
    let config = config::load_client(path)?;
    load_gateway(path, None).await?;
    let state = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => agent.home.join(".local/state"),
    };
    agent.install(ctx, path, &state.join("brout")).await?;
    print(&format!("loaded {LABEL}\nconfigured address: http://{}\nplist: {}\n", config.listen, agent.path.display()));
    Ok(())
}

async fn status(ctx: &CancellationToken, agent: &Agent) -> Result<(), String> {
    let s = agent.status(ctx).await?;
    if !s.loaded {
        print("not loaded\n");
        return Ok(());
    }
    print(&launchd_says(&s));
    let installed = agent.read()?;
    if !installed.stderr.is_empty() {
        print(&format!("stderr: {}\n", installed.stderr));
        if s.last_exit.parse::<i64>().is_ok_and(|code| code != 0) {
            print(&format!("last exit was nonzero; see {}\n", installed.stderr));
        }
    }
    let mut problems = Vec::new();
    match installed.args.first() {
        None => problems.push("installed plist has no executable in ProgramArguments".into()),
        Some(binary) => {
            print(&format!("binary: {binary}\n"));
            match std::fs::metadata(binary) {
                Err(err) => problems.push(format!("installed binary {binary}: {}", path_error("stat", Path::new(binary), &err))),
                Ok(info) if !info.is_file() || info.permissions().mode() & 0o111 == 0 => problems.push(format!("installed binary {binary} is not executable")),
                Ok(_) => {}
            }
        }
    }
    match installed.config_path() {
        Err(err) => problems.push(err),
        Ok(path) => {
            print(&format!("config: {path}\n"));
            match config::load_client(Path::new(path)) {
                Err(err) => problems.push(err),
                Ok(config) => print(&format!("configured address: http://{}\n", config.listen)),
            }
        }
    }
    if problems.is_empty() { Ok(()) } else { Err(problems.join("\n")) }
}

fn launchd_says(s: &Status) -> String {
    let state = match s.state.as_str() {
        "" => "loaded (state unknown)".into(),
        state => format!("loaded {LABEL}\nstate: {state}"),
    };
    let pid = s.pid.map_or("unknown".into(), |pid| pid.to_string());
    let last_exit = if s.last_exit.is_empty() { "unknown" } else { &s.last_exit };
    format!("{state}\npid: {pid}\nlast exit code: {last_exit}\n")
}
