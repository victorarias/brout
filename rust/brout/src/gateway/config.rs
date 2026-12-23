use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time;

use super::toml::{self, Document};
use super::Error;
use crate::golang::json::{self, Encode, Kind, Path, Value, Writer};
use crate::golang::{duration_string, parse_duration, quote};

/// Bounds one call to one provider. It must sit past measured provider latency
/// and well under the TypeSafe SDK's 10 s attempt timeout (F5), or a hanging
/// first attempt never reaches failover.
///
/// The receipt is the measurement on DefaultAttemptTimeout in
/// gateway/config.go: at most 0.85 s over 40 runs against TypeSafe, and 2.7 s
/// for the slowest call seen, OpenAI's first of a session.
pub const DEFAULT_ATTEMPT_TIMEOUT: time::Duration = time::Duration::from_secs(4);

/// A document: the providers brout calls and the order an auto request tries
/// their models in. It has one shape in Rust, in TOML ([`parse_toml`] and
/// [`Config::toml`]) and in JSON ([`Config::from_json`] and
/// [`encode`](crate::decision::encode)).
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Model ids "<provider>/<model>", tried in order by an auto request.
    pub routing: Vec<String>,
    /// Bounds each attempt; zero means [`DEFAULT_ATTEMPT_TIMEOUT`].
    pub attempt_timeout: Duration,
    /// Keyed by provider name, the prefix of its model ids.
    pub providers: BTreeMap<String, Provider>,
}

/// One upstream API. A provider named typesafe, subq or openai is built in and
/// needs no protocol; any other name must set one.
#[derive(Clone, Debug, Default)]
pub struct Provider {
    /// [`OPENAI`], [`SYSTEM_ONE`], or "" for a built-in provider.
    pub protocol: String,
    /// "" for the built-in provider's own; required for a custom systemone
    /// provider.
    pub base_url: String,
    /// Sent as Authorization: Bearer <key>.
    pub api_key: Secret,
    /// Names an environment variable that holds the key.
    pub api_key_env: String,
    /// Header name to value, sent on every request.
    pub headers: BTreeMap<String, Secret>,
    /// Header name to the environment variable that holds its value.
    pub headers_env: BTreeMap<String, String>,
}

/// The protocol of OpenAI's POST /v1/decisions.
pub const OPENAI: &str = "openai";
/// The protocol of POST /v1/systemone.
pub const SYSTEM_ONE: &str = "systemone";

/// The protocol of a provider brout knows by name. Any other section names its
/// protocol.
pub(super) fn builtin(name: &str) -> Option<&'static str> {
    match name {
        "typesafe" | "subq" => Some(SYSTEM_ONE),
        "openai" => Some(OPENAI),
        _ => None,
    }
}

/// Nanoseconds that encode as text, such as "4s". A document can hold a negative
/// one until its rules are checked.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Duration(pub i64);

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&duration_string(self.0))
    }
}

/// A write-only value: an API key or a header value. It never prints its value:
/// Display and Debug show "true" for one that is set or kept. It encodes as its
/// value only, in JSON and TOML, so a store can save it; Gateway::config returns
/// every secret as kept.
#[derive(Clone, Default)]
pub struct Secret(Held);

#[derive(Clone, Default)]
enum Held {
    #[default]
    None,
    /// The mark true in place of a secret. In a read it says a secret is
    /// stored. In Gateway::apply it says keep the stored one.
    Kept,
    Value(Arc<str>),
}

impl Secret {
    /// The mark true, which stands for a stored secret.
    pub const KEPT: Secret = Secret(Held::Kept);

    /// A secret that holds value, or none for "".
    pub fn set(value: &str) -> Secret {
        if value.is_empty() { Secret::default() } else { Secret(Held::Value(value.into())) }
    }

    pub fn is_none(&self) -> bool {
        matches!(self.0, Held::None)
    }

    pub fn is_kept(&self) -> bool {
        matches!(self.0, Held::Kept)
    }

    /// The value; "" for none or kept.
    pub(super) fn reveal(&self) -> &str {
        match &self.0 {
            Held::Value(value) => value,
            Held::None | Held::Kept => "",
        }
    }

    pub(super) fn keep(kept: bool) -> Result<Secret, String> {
        if kept { Ok(Secret::KEPT) } else { Err("a secret is a string, or true to keep the stored one; false is neither".into()) }
    }

    pub(super) fn wrong_type(go_type: &str) -> String {
        format!("a secret is a string, or true to keep the stored one, not {go_type}")
    }

    fn from_json(value: Value<'_>) -> Result<Secret, String> {
        match value.kind() {
            Kind::Null => Ok(Secret::default()),
            Kind::String => Ok(Secret::set(&value.string().unwrap_or_default())),
            Kind::Bool => Secret::keep(value.raw() == b"true"),
            Kind::Number => Err(Secret::wrong_type("float64")),
            Kind::Array => Err(Secret::wrong_type("[]interface {}")),
            Kind::Object => Err(Secret::wrong_type("map[string]interface {}")),
        }
    }

    /// The secret as a TOML value; "" for none.
    fn toml(&self) -> String {
        if self.is_kept() { "true".into() } else { toml::string(self.reveal()) }
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.is_none() { "" } else { "true" })
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            Held::None => "Secret(none)",
            Held::Kept => "Secret(kept)",
            Held::Value(_) => "Secret(set)",
        })
    }
}

impl Encode for Secret {
    fn encode(&self, w: &mut Writer) {
        match &self.0 {
            Held::None => w.null(),
            Held::Kept => w.bool(true),
            Held::Value(value) => w.html_string(value),
        }
    }
}

/// The [log] table of config.toml.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Log {
    pub enabled: Option<bool>,
    pub dir: Option<String>,
}

/// The keys of config.toml that belong to the brout serve process, not to the
/// document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Host {
    pub listen: Option<String>,
    pub log: Option<Log>,
}

impl Host {
    /// Reads the host fields of config.toml's text and nothing else in it.
    pub fn parse(data: &[u8]) -> Result<Host, Error> {
        let file = Document::parse(data)?;
        Ok(Host { listen: file.string("listen")?, log: file.log()? })
    }
}

/// Reads a document from config.toml's text, and names the host fields it has,
/// listen and log, which are not part of the document. A field brout does not
/// know is an error. This checks the text, not the rules, which Gateway::apply
/// checks. A secret may be true, for [`Secret::KEPT`].
pub fn parse_toml(data: &[u8]) -> Result<(Config, Vec<&'static str>), Error> {
    let file = Document::parse(data)?;
    file.string("listen")?;
    file.log()?;
    let mut doc = Config { routing: file.strings("routing")?, ..Config::default() };
    let attempt_timeout = file.string("attempt_timeout")?;
    doc.providers = file.providers()?.into_iter().collect();
    let unknown = file.unknown();
    if let Some(first) = unknown.first() {
        return Err(Error::field(first, format!("unknown field {}", unknown.join(", "))));
    }
    if let Some(text) = attempt_timeout {
        doc.attempt_timeout = match parse_duration(&text) {
            Ok(d) if d > 0 => Duration(d),
            _ => return Err(not_positive(&text)),
        };
    }
    let host = ["listen", "log"].into_iter().filter(|key| file.defines(key)).collect();
    Ok((doc, host))
}

pub(super) fn not_positive(timeout: &str) -> Error {
    Error::field("attempt_timeout", format!("attempt_timeout {} is not a positive duration such as \"4s\"", quote(timeout)))
}

impl Config {
    /// The document as config.toml text, with no host fields. parse_toml reads it
    /// back. A kept secret encodes as true, and a set one as its value, so the
    /// text holds every secret the document holds.
    pub fn toml(&self) -> String {
        let mut out = String::new();
        if !self.routing.is_empty() {
            let ids: Vec<String> = self.routing.iter().map(|id| toml::string(id)).collect();
            out.push_str(&format!("routing = [{}]\n", ids.join(", ")));
        }
        if self.attempt_timeout.0 != 0 {
            out.push_str(&format!("attempt_timeout = \"{}\"\n", self.attempt_timeout));
        }
        if self.providers.is_empty() {
            return out;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("[providers]\n");
        for (name, p) in &self.providers {
            let section = format!("providers.{}", toml::key(name));
            out.push_str(&format!("[{section}]\n"));
            let key = if p.api_key.is_none() { String::new() } else { p.api_key.toml() };
            let text = |s: &str| if s.is_empty() { String::new() } else { toml::string(s) };
            for (field, value) in [("protocol", text(&p.protocol)), ("base_url", text(&p.base_url)), ("api_key", key), ("api_key_env", text(&p.api_key_env))] {
                if !value.is_empty() {
                    out.push_str(&format!("{field} = {value}\n"));
                }
            }
            let headers: Vec<_> = p.headers.iter().map(|(h, v)| (h, v.toml())).collect();
            let headers_env: Vec<_> = p.headers_env.iter().map(|(h, v)| (h, toml::string(v))).collect();
            for (table, members) in [("headers", headers), ("headers_env", headers_env)] {
                if !members.is_empty() {
                    out.push_str(&format!("[{section}.{table}]\n"));
                }
                for (h, value) in members {
                    out.push_str(&format!("{} = {value}\n", toml::key(h)));
                }
            }
        }
        out
    }

    /// Reads a document from its JSON, as json.Unmarshal does: a field brout does
    /// not know is skipped.
    pub fn from_json(data: &[u8]) -> Result<Config, String> {
        Config::decode(json::unmarshal(data)?, false)
    }

    /// Reads a document from JSON. strict refuses a field brout does not know.
    pub(crate) fn decode(value: Value<'_>, strict: bool) -> Result<Config, String> {
        let mut doc = Config::default();
        json::members(value, &Path::Root("gateway.Config"), "gateway.Config", |key, value, path| {
            match key.as_str() {
                k if json::names(k, "routing") => json::elements(value, path, "[]string", &mut doc.routing, |value, path, id| json::string(value, path, "string", id))?,
                k if json::names(k, "attempt_timeout") => match value.kind() {
                    Kind::Null => {}
                    Kind::String => doc.attempt_timeout = Duration(parse_duration(&value.string().unwrap_or_default())?),
                    _ => return Err(json::mismatch(value, path, "gateway.Duration") + ": JSON value must be string type"),
                },
                k if json::names(k, "providers") => {
                    let some = json::members(value, path, "map[string]gateway.Provider", |name, value, path| {
                        doc.providers.insert(name, Provider::decode(value, path, strict)?);
                        Ok(())
                    })?;
                    if !some {
                        doc.providers.clear();
                    }
                }
                _ => unknown(&key, strict)?,
            }
            Ok(())
        })?;
        Ok(doc)
    }
}

/// The error of json.Decoder.DisallowUnknownFields.
pub(crate) fn unknown(key: &str, strict: bool) -> Result<(), String> {
    if strict { Err(format!("json: unknown field {}", quote(key))) } else { Ok(()) }
}

impl Provider {
    fn decode(value: Value<'_>, path: &Path<'_>, strict: bool) -> Result<Provider, String> {
        let mut p = Provider::default();
        json::members(value, path, "gateway.Provider", |key, value, path| {
            match key.as_str() {
                k if json::names(k, "protocol") => json::string(value, path, "gateway.Protocol", &mut p.protocol)?,
                k if json::names(k, "base_url") => json::string(value, path, "string", &mut p.base_url)?,
                k if json::names(k, "api_key") => p.api_key = Secret::from_json(value)?,
                k if json::names(k, "api_key_env") => json::string(value, path, "string", &mut p.api_key_env)?,
                k if json::names(k, "headers") => {
                    let some = json::members(value, path, "map[string]gateway.Secret", |name, value, _| {
                        p.headers.insert(name, Secret::from_json(value)?);
                        Ok(())
                    })?;
                    if !some {
                        p.headers.clear();
                    }
                }
                k if json::names(k, "headers_env") => {
                    let some = json::members(value, path, "map[string]string", |name, value, path| {
                        let mut env = String::new();
                        json::string(value, path, "string", &mut env)?;
                        p.headers_env.insert(name, env);
                        Ok(())
                    })?;
                    if !some {
                        p.headers_env.clear();
                    }
                }
                _ => unknown(&key, strict)?,
            }
            Ok(())
        })?;
        Ok(p)
    }
}

impl Encode for Config {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            if !self.routing.is_empty() {
                w.key("routing").array(|w| self.routing.iter().for_each(|id| w.string(id)));
            }
            if self.attempt_timeout.0 != 0 {
                w.key("attempt_timeout").string(&self.attempt_timeout.to_string());
            }
            if !self.providers.is_empty() {
                w.key("providers").object(|w| self.providers.iter().for_each(|(name, p)| p.encode(w.key(name))));
            }
        });
    }
}

impl Encode for Provider {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            if !self.protocol.is_empty() {
                w.key("protocol").string(&self.protocol);
            }
            if !self.base_url.is_empty() {
                w.key("base_url").string(&self.base_url);
            }
            if !self.api_key.is_none() {
                self.api_key.encode(w.key("api_key"));
            }
            if !self.api_key_env.is_empty() {
                w.key("api_key_env").string(&self.api_key_env);
            }
            if !self.headers.is_empty() {
                w.key("headers").object(|w| self.headers.iter().for_each(|(h, v)| v.encode(w.key(h))));
            }
            if !self.headers_env.is_empty() {
                w.key("headers_env").object(|w| self.headers_env.iter().for_each(|(h, v)| w.key(h).string(v)));
            }
        });
    }
}
