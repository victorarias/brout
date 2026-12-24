//! Reads the host fields of brout's config.toml, listen and [log], which belong to
//! the brout serve process. The document, the providers and routing, belongs to
//! [`brout::gateway`].

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use brout::gateway::{Host, parse_toml};
use brout::golang::read_error;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:7979";

/// A config to copy, printed when none exists.
pub const SAMPLE: &str = r#"listen = "127.0.0.1:7979"
routing = ["typesafe/jev-latest"]
# attempt_timeout = "4s"

[providers.typesafe]
api_key_env = "TYPESAFE_API_KEY"       # or api_key = "..."; brout run by launchd needs api_key
# base_url = "https://api.typesafe.ai"

# [providers.subq]
# api_key = "..."

# [providers.openai]
# api_key_env = "OPENAI_API_KEY"

[log]
enabled = true
# dir = "~/.local/state/brout/logs"
"#;

/// The host fields: what serve needs beside the document, and what brout's client
/// commands need from the config.
pub struct Client {
    pub listen: String,
    pub log: Log,
}

pub struct Log {
    pub enabled: bool,
    pub dir: PathBuf,
}

/// $XDG_CONFIG_HOME/brout/config.toml, or ~/.config/brout/config.toml.
pub fn default_path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("brout/config.toml")
}

/// Reads the host fields of the config at path, with their defaults. It checks the
/// whole file's text, as [`parse_toml`] does, but resolves no keys, so the client
/// commands work in a shell that lacks serve's api_key_env variables. Every error
/// names path.
pub fn load_client(path: &Path) -> Result<Client, String> {
    let shown = path.display();
    let data = match std::fs::read(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(format!("no config at {shown}; create it, for example:\n\n{SAMPLE}")),
        read => read.map_err(|err| format!("{shown}: {}", read_error(path, &err)))?,
    };
    let host = parse_toml(&data).and_then(|_| Host::parse(&data)).map_err(|err| format!("{shown}: {err}"))?;
    let log = host.log.unwrap_or_default();
    Ok(Client {
        listen: host.listen.unwrap_or_else(|| DEFAULT_LISTEN.into()),
        log: Log {
            enabled: log.enabled.unwrap_or(true),
            dir: match log.dir.filter(|dir| !dir.is_empty()) {
                Some(dir) => expand_home(&dir),
                None => xdg("XDG_STATE_HOME", ".local/state").join("brout/logs"),
            },
        },
    })
}

fn xdg(name: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(name) {
        Some(dir) if !dir.is_empty() => dir.into(),
        _ => home().join(fallback),
    }
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        // join would take a rest that starts with / as the whole path.
        Some(rest) => home().join(rest.trim_start_matches('/')),
        None => path.into(),
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").unwrap_or_default().into()
}
