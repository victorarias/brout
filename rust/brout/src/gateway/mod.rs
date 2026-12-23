//! Owns brout's document, the providers and routing list, and the live router
//! built from it. brout serve runs one, and so can any program that hosts brout:
//!
//! ```no_run
//! use std::sync::Arc;
//! use brout::{gateway::{self, Gateway}, server};
//!
//! # async fn host() -> Result<(), gateway::Error> {
//! let gateway = Arc::new(Gateway::new(gateway::Options {
//!     store: Some(gateway::file("config.toml")),
//!     env: Some(Arc::new(|name| std::env::var(name).ok())),
//!     ..Default::default()
//! }));
//! gateway.reload().await?; // the error names the bad field
//! let server = server::Server::new(server::Options::new(gateway));
//! # Ok(())
//! # }
//! ```
//!
//! apply replaces the document with no restart: the next request runs on the new
//! router, and a request already in flight finishes on the old one. Secrets are
//! write-only: config returns [`Secret::KEPT`] in place of each one.

mod config;
mod file;
mod toml;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time;

use tokio_util::sync::CancellationToken;

pub(crate) use config::unknown;
pub use config::{Config, DEFAULT_ATTEMPT_TIMEOUT, Duration, Host, Log, OPENAI, Provider, SYSTEM_ONE, Secret, parse_toml};
pub use file::file;

use crate::BoxFuture;
use crate::decision::{Choice, Question, Request, Type};
use crate::golang::{canonical_header, quote};
use crate::provider::{self, openai, systemone};
use crate::router::{self, Attempt, Clock, Decided, RealClock, Router};

/// Why a gateway refused a document, or why its store failed.
#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    /// The bad field as config.toml spells it, such as "routing[1]" or
    /// "providers.gateway.base_url", when a document broke a rule.
    pub field: Option<String>,
    /// It names the field too.
    pub message: String,
}

impl Error {
    pub fn field(field: &str, message: impl Into<String>) -> Error {
        Error { field: Some(field.into()), message: message.into() }
    }
}

impl From<String> for Error {
    fn from(message: String) -> Error {
        Error { field: None, message }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// Where a host keeps the document. Every secret it loads and saves is set,
/// never kept.
pub trait Store: Send + Sync {
    fn load(&self) -> BoxFuture<'_, Result<Config, Error>>;
    fn save(&self, doc: Config) -> BoxFuture<'_, Result<(), Error>>;
}

/// Looks a variable up in the host's environment.
pub type Env = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Configures a [`Gateway`].
#[derive(Clone, Default)]
pub struct Options {
    /// None keeps the document in memory.
    pub store: Option<Arc<dyn Store>>,
    /// Resolves api_key_env and headers_env; None refuses them.
    pub env: Option<Env>,
    /// Makes the provider calls; None makes one.
    pub client: Option<reqwest::Client>,
    /// None is [`RealClock`].
    pub clock: Option<Arc<dyn Clock>>,
}

/// Turns a document into a router, keeps the current router, and swaps it when
/// the document changes. decide, routing, config and test never touch the store.
/// Many tasks may call every method at once.
pub struct Gateway {
    store: Option<Arc<dyn Store>>,
    env: Option<Env>,
    client: reqwest::Client,
    clock: Arc<dyn Clock>,
    /// One apply or reload at a time. It is held across the store's work, so
    /// what the store saved last is what serves.
    writing: tokio::sync::Mutex<()>,
    /// Held only to read or replace the pointer.
    current: Mutex<Arc<Snapshot>>,
}

/// A document that passed the rules and was saved, with the router built from
/// it.
#[derive(Clone)]
struct Snapshot {
    doc: Config,
    router: Arc<Router>,
}

impl Gateway {
    /// A gateway with an empty document, which answers an auto request with
    /// no_model_fits. Call reload to load the store's document.
    ///
    /// With no client in options it makes one, which panics when the system's
    /// TLS cannot start, as [`reqwest::Client::new`] does.
    pub fn new(options: Options) -> Gateway {
        let client = options.client.unwrap_or_else(|| reqwest::Client::builder().user_agent("brout").build().expect("the system's TLS starts"));
        let clock = options.clock.unwrap_or_else(|| Arc::new(RealClock));
        let router = Router::new(BTreeMap::new(), Vec::new(), DEFAULT_ATTEMPT_TIMEOUT, clock.clone());
        let empty = Snapshot { doc: Config::default(), router: Arc::new(router) };
        Gateway { store: options.store, env: options.env, client, clock, writing: Default::default(), current: Mutex::new(Arc::new(empty)) }
    }

    fn current(&self) -> Arc<Snapshot> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn swap(&self, doc: Config, router: Router) {
        let next = Arc::new(Snapshot { doc, router: Arc::new(router) });
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = next;
    }

    /// Loads the document from the store, checks it and swaps to it. A refused
    /// document leaves the old one serving. With no store it does nothing.
    pub async fn reload(&self) -> Result<(), Error> {
        let Some(store) = &self.store else { return Ok(()) };
        let _writing = self.writing.lock().await;
        let doc = store.load().await?;
        let router = self.build(&doc)?;
        self.swap(doc, router);
        Ok(())
    }

    /// Replaces the document. Each kept secret takes the stored value of the
    /// provider of the same name, and is refused when that provider's base_url or
    /// protocol changed. apply checks the result by the rules of config.toml,
    /// saves it to the store and swaps to it. Applying calls no provider. A
    /// refused document, whose error names a field, or a failed save leaves the
    /// old one serving.
    ///
    /// Run the future to its end. Dropped while the store saves, it can leave the
    /// new document saved and the old one serving, until the next reload.
    pub async fn apply(&self, doc: Config) -> Result<(), Error> {
        let _writing = self.writing.lock().await;
        let doc = keep(doc, &self.current().doc)?;
        let router = self.build(&doc)?;
        if let Some(store) = &self.store {
            store.save(doc.clone()).await?;
        }
        self.swap(doc, router);
        Ok(())
    }

    /// The current document with [`Secret::KEPT`] in place of every secret.
    pub fn config(&self) -> Config {
        let mut doc = self.current().doc.clone();
        for p in doc.providers.values_mut() {
            for secret in p.headers.values_mut().chain([&mut p.api_key]) {
                if !secret.is_none() {
                    *secret = Secret::KEPT;
                }
            }
        }
        doc
    }

    /// Answers request on the current router, as [`Router::decide`] does.
    pub async fn decide(&self, ctx: &CancellationToken, request: &Request) -> Decided {
        let router = self.current().router.clone();
        router.decide(ctx, request).await
    }

    /// The current routing list.
    pub fn routing(&self) -> Vec<String> {
        self.current().router.routing().to_vec()
    }

    /// Sends one small choice question to model, such as "gateway/gpt-6-luna", and
    /// returns the attempt: status 200 when the model answered, the provider's
    /// status or 0 and an error when it did not. A model the current document
    /// cannot call, or no model, returns an attempt with status 0 and the reason
    /// in error.
    pub async fn test(&self, ctx: &CancellationToken, model: &str) -> Attempt {
        if model.is_empty() {
            return Attempt { error: "name a model to test, such as typesafe/jev-latest".into(), ..Attempt::default() };
        }
        let (result, mut attempts) = self.decide(ctx, &test_request(model)).await;
        attempts.pop().unwrap_or_else(|| {
            let error = result.err().map(|err| err.to_string()).unwrap_or_default();
            Attempt { model: model.into(), error, ..Attempt::default() }
        })
    }

    /// Turns a document into a router, by the rules config.toml has always had.
    /// Every error names a field.
    fn build(&self, doc: &Config) -> Result<Router, Error> {
        let timeout = match doc.attempt_timeout.0 {
            0 => DEFAULT_ATTEMPT_TIMEOUT,
            nanos => time::Duration::from_nanos(u64::try_from(nanos).map_err(|_| config::not_positive(&doc.attempt_timeout.to_string()))?),
        };

        let mut providers = BTreeMap::new();
        for (name, p) in &doc.providers {
            providers.insert(name.clone(), self.adapter(name, p)?);
        }

        for (i, id) in doc.routing.iter().enumerate() {
            let field = format!("routing[{i}]");
            let (name, model) = router::cut(id);
            if model.unwrap_or_default().is_empty() {
                let message = format!("routing entry {} is not a model id <provider>/<model>, such as typesafe/jev-latest", quote(id));
                return Err(Error::field(&field, message));
            }
            if !providers.contains_key(name) {
                let message = format!("routing entry {} names provider {}, which has no [providers.{name}] section", quote(id), quote(name));
                return Err(Error::field(&field, message));
            }
        }
        Ok(Router::new(providers, doc.routing.clone(), timeout, self.clock.clone()))
    }

    /// Checks one provider and makes its adapter, with its key and headers
    /// resolved.
    fn adapter(&self, name: &str, p: &Provider) -> Result<Arc<dyn provider::Provider>, Error> {
        let field = format!("providers.{name}");
        let known = config::builtin(name);
        let protocol = match (p.protocol.as_str(), known) {
            ("", Some(known)) => known,
            ("", None) => {
                let message = format!("[{field}] is not a provider brout knows (typesafe, subq, openai); set protocol = \"openai\" or \"systemone\"");
                return Err(Error::field(&field, message));
            }
            (protocol, _) if protocol != OPENAI && protocol != SYSTEM_ONE => {
                let message = format!("{field}.protocol {} is not \"openai\" or \"systemone\"", quote(protocol));
                return Err(Error::field(&format!("{field}.protocol"), message));
            }
            (protocol, Some(known)) if protocol != known => {
                let message = format!("{field}.protocol {} does not match the built-in {name} provider, which speaks {}; drop protocol or rename the section", quote(protocol), quote(known));
                return Err(Error::field(&format!("{field}.protocol"), message));
            }
            (protocol, _) => protocol,
        };
        if known.is_none() && protocol == SYSTEM_ONE && p.base_url.is_empty() {
            let message = format!("{field} needs base_url; a custom systemone provider has no default");
            return Err(Error::field(&format!("{field}.base_url"), message));
        }

        let headers = self.headers(&field, p)?;
        if protocol == OPENAI {
            let base_url = if p.base_url.is_empty() { openai::DEFAULT_BASE_URL } else { &p.base_url };
            return Ok(Arc::new(openai::Adapter::new(name, base_url, &headers, self.client.clone())));
        }
        let mut spec = match name {
            "typesafe" => systemone::TYPE_SAFE,
            "subq" => systemone::SUB_Q,
            _ => systemone::Spec::default(), // a custom provider: the rules above require its base_url
        };
        if !p.base_url.is_empty() {
            spec.base_url = p.base_url.clone().into();
        }
        Ok(Arc::new(systemone::Adapter::new(name, spec, &headers, self.client.clone())))
    }

    /// Resolves the key and headers of the provider at field.
    fn headers(&self, field: &str, p: &Provider) -> Result<provider::Headers, Error> {
        // A kept secret here came from a store, which must hold values.
        let unkept = |source: &str, secret: &Secret| match secret.is_kept() {
            true => Err(Error::field(source, format!("{source} is true, which keeps a stored secret, but the store holds none; give the secret"))),
            false => Ok(()),
        };
        // An empty variable counts as none.
        let env = |env: &Env, name: &str| env(name).filter(|value| !value.is_empty());

        let mut source = format!("{field}.api_key");
        unkept(&source, &p.api_key)?;
        let mut key = p.api_key.reveal().to_string();
        if !key.is_empty() && !p.api_key_env.is_empty() {
            return Err(Error::field(&source, format!("{field} sets both api_key and api_key_env; keep one")));
        }
        if !p.api_key_env.is_empty() {
            source = format!("{field}.api_key_env");
            let names = format!("{source} names {}", p.api_key_env);
            key = match &self.env {
                None => return Err(Error::field(&source, format!("{names}; launchd does not inherit your shell environment; put the key in the config as api_key"))),
                Some(lookup) => env(lookup, &p.api_key_env).ok_or_else(|| {
                    Error::field(&source, format!("{names}, which is not set in brout's environment (launchd does not pass on your shell's); put the key in the config as api_key"))
                })?,
            };
        }
        if key.is_empty() && p.headers.is_empty() && p.headers_env.is_empty() {
            return Err(Error::field(field, format!("{field} needs api_key, api_key_env, headers or headers_env")));
        }

        // from records where each header came from, by canonical name, so a
        // header set twice in any case is an error that names both places.
        let mut headers = provider::Headers::new();
        let mut from: BTreeMap<String, String> = BTreeMap::new();
        let mut set = |header: &str, value: &str, source: String| {
            let canonical = canonical_header(header);
            if canonical == "Content-Type" {
                return Err(Error::field(&source, format!("{source} sets {canonical}, which brout sets itself")));
            }
            if let Some(previous) = from.get(&canonical) {
                return Err(Error::field(&source, format!("{previous} and {source} both set the {canonical} header; keep one")));
            }
            headers.insert(canonical.clone(), value.into());
            from.insert(canonical, source);
            Ok(())
        };
        if !key.is_empty() {
            set("Authorization", &format!("Bearer {key}"), source)?;
        }
        for (h, value) in &p.headers {
            let source = format!("{field}.headers.{}", quote(h));
            unkept(&source, value)?;
            set(h, value.reveal(), source)?;
        }
        for (h, name) in &p.headers_env {
            let source = format!("{field}.headers_env.{}", quote(h));
            let Some(lookup) = &self.env else {
                let message = format!("{source} names {name}; launchd does not inherit your shell environment; put the value in the config under headers");
                return Err(Error::field(&source, message));
            };
            let Some(value) = env(lookup, name) else {
                let message = format!("{source} names {name}, which is not set in brout's environment; put the value in the config under headers");
                return Err(Error::field(&source, message));
            };
            set(h, &value, source)?;
        }
        Ok(headers)
    }
}

/// The small question test asks: one choice, which every provider brout knows
/// accepts.
fn test_request(model: &str) -> Request {
    let choice = |name: &str| Choice { name: name.into(), ..Choice::default() };
    let question = Question {
        kind: Type::Choice,
        instructions: "\"Does the text mention a model?\"".into(),
        choices: vec![choice("yes"), choice("no")],
        ..Question::default()
    };
    Request { model: model.into(), state: "\"brout checks that a model answers.\"".into(), questions: [("check".into(), question)].into() }
}

/// Fills each kept secret of doc from stored, the current document (D3).
fn keep(mut doc: Config, stored: &Config) -> Result<Config, Error> {
    let nothing = Provider::default();
    for (name, p) in &mut doc.providers {
        let field = format!("providers.{name}");
        let old = stored.providers.get(name).unwrap_or(&nothing);
        let changed = if p.base_url != old.base_url {
            Some("base_url")
        } else if p.protocol != old.protocol {
            Some("protocol")
        } else {
            None
        };
        let take = |source: String, secret: &mut Secret, old: Option<&Secret>| {
            if !secret.is_kept() {
                return Ok(());
            }
            let Some(old) = old.filter(|old| !old.is_none()) else {
                return Err(Error::field(&source, format!("{source} is true, which keeps the stored secret, but none is stored; give the secret")));
            };
            if let Some(changed) = changed {
                return Err(Error::field(&source, format!("{source} is true, which keeps the stored secret, but {field}.{changed} changed; give the secret again")));
            }
            *secret = old.clone();
            Ok(())
        };
        take(format!("{field}.api_key"), &mut p.api_key, Some(&old.api_key))?;
        for (h, secret) in &mut p.headers {
            take(format!("{field}.headers.{}", quote(h)), secret, old.headers.get(h))?;
        }
    }
    Ok(doc)
}
