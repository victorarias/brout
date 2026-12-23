//! Manages brout's per-user macOS LaunchAgent.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf, absolute};
use std::process::ExitStatus;

use brout::golang::{os_error, path_error, read_error};
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::Event;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

pub const LABEL: &str = "io.github.victorarias.brout";

/// Manages one LaunchAgent per macOS account. HOME selects its files, but
/// launchd's gui domain belongs to the account, regardless of HOME.
pub struct Agent {
    pub path: PathBuf,
    pub home: PathBuf,
    domain: String,
}

/// Keeps registration separate from optional launchd diagnostics. launchctl print
/// is human output, so missing or changed fields stay unknown.
#[derive(Default)]
pub struct Status {
    pub loaded: bool,
    /// "" when unknown.
    pub state: String,
    pub pid: Option<u32>,
    /// "" when unknown.
    pub last_exit: String,
}

/// The installed paths, independent of the config's validity.
#[derive(Default)]
pub struct Definition {
    pub args: Vec<String>,
    pub stderr: String,
}

/// Why launchctl did not do what it was asked.
struct Failure {
    code: Option<i32>,
    message: String,
}

impl Agent {
    pub fn new() -> Result<Agent, String> {
        if !cfg!(target_os = "macos") {
            return Err("brout service requires macOS; run brout serve in the foreground on this platform".into());
        }
        let home = std::env::var_os("HOME").filter(|home| !home.is_empty()).ok_or("$HOME is not defined")?;
        let home = PathBuf::from(home);
        Ok(Agent {
            path: home.join("Library/LaunchAgents").join(format!("{LABEL}.plist")),
            home,
            domain: format!("gui/{}", rustix::process::getuid().as_raw()),
        })
    }

    pub async fn status(&self, ctx: &CancellationToken) -> Result<Status, String> {
        let out = match self.launchctl(ctx, &["print", &self.target()]).await {
            // launchctl print returns 113 when the service is not registered.
            Err(Failure { code: Some(113), .. }) => return Ok(Status::default()),
            out => out.map_err(|err| err.message)?,
        };
        let mut s = Status { loaded: true, ..Status::default() };
        for line in out.split('\n') {
            // Nested coalitions also have a state. Only read top-level fields in the
            // observed print format; do not guess when the format changes.
            if let Some(value) = line.strip_prefix("\tstate = ") {
                s.state = value.trim().into();
            } else if let Some(value) = line.strip_prefix("\tpid = ") {
                s.pid = value.trim().parse().ok().filter(|pid| *pid > 0).or(s.pid);
            } else if let Some(value) = line.strip_prefix("\tlast exit code = ") {
                s.last_exit = value.trim().into();
            }
        }
        Ok(s)
    }

    /// Writes the plist and loads it. An existing registration must be uninstalled
    /// first, including when another HOME owns its files.
    pub async fn install(&self, ctx: &CancellationToken, config: &Path, state: &Path) -> Result<(), String> {
        if self.status(ctx).await?.loaded {
            return Err("brout service is already loaded; run brout service uninstall from its installing HOME first".into());
        }
        let executable = std::env::current_exe().and_then(fs::canonicalize).map_err(|err| os_error(&err))?;
        let config = absolute(config).map_err(|err| os_error(&err))?;
        let state = absolute(state).map_err(|err| os_error(&err))?;
        for dir in [self.path.parent().unwrap_or(&self.path), &state] {
            DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|err| path_error("mkdir", dir, &err))?;
        }
        let body = self.plist(&executable, &config, &state);
        let written = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&self.path);
        written.and_then(|mut file| file.write_all(body.as_bytes())).map_err(|err| path_error("open", &self.path, &err))?;

        let loaded = self.launchctl(ctx, &["bootstrap", &self.domain, &self.path.to_string_lossy()]).await;
        loaded.map(drop).map_err(|err| match fs::remove_file(&self.path) {
            Ok(()) => err.message,
            Err(cleanup) => format!("{}\nremove failed install plist {}: {}", err.message, self.path.display(), path_error("remove", &self.path, &cleanup)),
        })
    }

    /// Waits for launchd to stop the process before deleting its plist. A failed
    /// bootout leaves the plist available for a later cleanup attempt.
    pub async fn uninstall(&self, ctx: &CancellationToken) -> Result<(), String> {
        let loaded = self.status(ctx).await?.loaded;
        match fs::metadata(&self.path) {
            Err(err) if err.kind() == ErrorKind::NotFound && loaded => {
                let path = self.path.display();
                return Err(format!("brout service is still loaded, but its plist is missing at {path}; uninstall from the installing HOME or restore that plist before retrying"));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            found => found.map_err(|err| path_error("stat", &self.path, &err))?,
        };
        if loaded {
            self.launchctl(ctx, &["bootout", "--wait", &self.target()]).await.map_err(|err| err.message)?;
        }
        fs::remove_file(&self.path).map_err(|err| path_error("remove", &self.path, &err))
    }

    /// Reads direct children of the plist's root dictionary, so nested environment
    /// strings cannot be mistaken for ProgramArguments or log paths.
    pub fn read(&self) -> Result<Definition, String> {
        let body = fs::read_to_string(&self.path).map_err(|err| read_error(&self.path, &err))?;
        let children = root_children(&body).map_err(|err| format!("read {}: {err}", self.path.display()))?;
        let mut def = Definition::default();
        for pair in children.windows(2) {
            let [key, value] = pair else { continue };
            match (key.name.as_str(), key.text.as_str()) {
                ("key", "ProgramArguments") => def.args = value.strings.clone(),
                ("key", "StandardErrorPath") => def.stderr = value.text.clone(),
                _ => {}
            }
        }
        Ok(def)
    }

    fn target(&self) -> String {
        format!("{}/{LABEL}", self.domain)
    }

    /// Runs launchctl and returns what it printed. When ctx ends first, launchctl
    /// is killed.
    async fn launchctl(&self, ctx: &CancellationToken, args: &[&str]) -> Result<String, Failure> {
        let failure = |code, why: String| Failure { code, message: format!("launchctl [{}]: {why}", args.join(" ")) };
        let mut command = Command::new("launchctl");
        let out = tokio::select! {
            out = command.args(args).kill_on_drop(true).output() => out.map_err(|err| failure(None, os_error(&err)))?,
            () = ctx.cancelled() => return Err(failure(None, "context canceled".into())),
        };
        let printed = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
        if !out.status.success() {
            return Err(failure(out.status.code(), format!("{}: {}", ended(out.status), printed.trim())));
        }
        Ok(printed)
    }

    fn plist(&self, executable: &Path, config: &Path, state: &Path) -> String {
        let xml = |path: &Path| escape(&path.to_string_lossy());
        let state_home = match std::env::var("XDG_STATE_HOME") {
            Ok(dir) if !dir.is_empty() => format!("\n    <key>XDG_STATE_HOME</key><string>{}</string>", escape(&dir)),
            _ => String::new(),
        };
        let (executable, config, home) = (xml(executable), xml(config), xml(&self.home));
        let (stdout, stderr) = (xml(&state.join("service.stdout.log")), xml(&state.join("service.stderr.log")));
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{executable}</string>
    <string>serve</string>
    <string>--config</string>
    <string>{config}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>{home}</string>{state_home}
  </dict>
  <key>WorkingDirectory</key><string>{home}</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{stdout}</string>
  <key>StandardErrorPath</key><string>{stderr}</string>
</dict>
</plist>
"#
        )
    }
}

impl Definition {
    pub fn config_path(&self) -> Result<&str, String> {
        match self.args.as_slice() {
            [_, serve, flag, path] if serve == "serve" && flag == "--config" => Ok(path),
            _ => Err("installed plist has no brout serve --config arguments".into()),
        }
    }
}

fn ended(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit status {code}"),
        None => status.to_string(),
    }
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            c if c < ' ' || matches!(c, '\u{fffe}' | '\u{ffff}') => out.push(char::REPLACEMENT_CHARACTER),
            c => out.push(c),
        }
    }
    out
}

/// An element directly inside the plist's root dictionary.
#[derive(Default)]
struct Child {
    name: String,
    text: String,
    /// The text of each <string> directly inside it.
    strings: Vec<String>,
}

fn root_children(body: &str) -> Result<Vec<Child>, String> {
    let mut reader = quick_xml::Reader::from_str(body);
    reader.config_mut().expand_empty_elements = true;
    let mut open: Vec<String> = Vec::new();
    let mut children: Vec<Child> = Vec::new();
    loop {
        let event = reader.read_event().map_err(|err| err.to_string())?;
        // A child sits at plist/dict/<name>, and its strings one deeper.
        let in_root = open.get(1).is_some_and(|name| name == "dict");
        let text = match event {
            Event::Eof if open.is_empty() && !children.is_empty() => return Ok(children),
            Event::Eof => return Err("the plist ends early".into()),
            Event::Start(tag) => {
                let name = String::from_utf8_lossy(tag.local_name().as_ref()).into_owned();
                match (in_root, open.len(), children.last_mut()) {
                    (true, 2, _) => children.push(Child { name: name.clone(), ..Child::default() }),
                    (true, 3, Some(child)) if name == "string" => child.strings.push(String::new()),
                    _ => {}
                }
                open.push(name);
                continue;
            }
            Event::End(_) => {
                open.pop();
                continue;
            }
            Event::Text(text) => text.decode().map_err(|err| err.to_string())?.into_owned(),
            Event::CData(text) => text.decode().map_err(|err| err.to_string())?.into_owned(),
            Event::GeneralRef(name) => {
                let char = name.resolve_char_ref().map_err(|err| err.to_string())?;
                let name = name.decode().map_err(|err| err.to_string())?;
                match char {
                    Some(c) => c.into(),
                    None => resolve_predefined_entity(&name).ok_or_else(|| format!("unknown entity &{name};"))?.into(),
                }
            }
            _ => continue,
        };
        let string = open.get(3).is_some_and(|name| name == "string");
        match (in_root, open.len(), children.last_mut()) {
            (true, 3, Some(child)) => child.text.push_str(&text),
            (true, 4, Some(Child { strings, .. })) if string => strings.last_mut().into_iter().for_each(|s| s.push_str(&text)),
            _ => {}
        }
    }
}
