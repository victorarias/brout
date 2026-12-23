//! The adapter for providers that serve System One's POST /v1/systemone:
//! TypeSafe and SubQ share one wire and differ only in base URL and limits (F1).
//!
//! To call TypeSafe with a key and no config file:
//!
//! ```
//! use brout::provider::systemone::{Adapter, TYPE_SAFE};
//!
//! # let key = "";
//! let headers = [("Authorization".to_string(), format!("Bearer {key}"))].into();
//! let typesafe = Adapter::new("typesafe", TYPE_SAFE, &headers, reqwest::Client::new());
//! ```
//!
//! The built-in specs are [`TYPE_SAFE`] and [`SUB_Q`]. A System One endpoint of any
//! other name or address takes a [`Spec`] with its own base_url.

use std::borrow::Cow;

use bytes::Bytes;
use reqwest::Client;
use tokio_util::sync::CancellationToken;

use super::call::Endpoint;
use super::{Error, Headers, Limits, Provider, Range};
use crate::BoxFuture;
use crate::decision::{Request, Response};
use crate::golang::json::{self, Encode, Kind, Path, Writer};
use crate::golang::text;

// Known providers that speak System One, with their documented limits (F3). A
// custom systemone provider has no default base URL and unknown limits.

/// <https://api.typesafe.ai>. Its models are named "typesafe/<model>" in a
/// routing list, such as "typesafe/jev-latest".
pub const TYPE_SAFE: Spec = Spec {
    base_url: Cow::Borrowed("https://api.typesafe.ai"),
    limits: Limits { questions: Range { min: 0, max: 0 }, choice_options: Range { min: 1, max: 255 }, score_levels: Range { min: 1, max: 10 }, name_length: 0 },
};

/// <https://api.subq.ai>, such as "subq/subq-snap-1.1". brout's tests cover it
/// with fake servers only.
pub const SUB_Q: Spec = Spec {
    base_url: Cow::Borrowed("https://api.subq.ai"),
    limits: Limits { questions: Range { min: 1, max: 128 }, choice_options: Range { min: 2, max: 255 }, score_levels: Range { min: 2, max: 10 }, name_length: 100 },
};

/// What differs between System One providers.
#[derive(Clone, Debug, Default)]
pub struct Spec {
    /// Scheme and host, without /v1/systemone; a trailing slash is dropped.
    pub base_url: Cow<'static, str>,
    /// What the router checks before it calls the provider.
    pub limits: Limits,
}

/// Calls one System One provider.
pub struct Adapter {
    name: String, // provider name, such as "typesafe"; prefixes model ids in messages
    limits: Limits,
    endpoint: Endpoint,
}

impl Adapter {
    /// An adapter for the System One provider called name, the prefix of its
    /// model ids in a routing list. headers is sent on every request, so it
    /// carries the credentials, such as Authorization: Bearer <key>. client
    /// makes the calls; the router's attempt timeout bounds each one, so client
    /// needs none.
    pub fn new(name: &str, spec: Spec, headers: &Headers, client: Client) -> Adapter {
        Adapter { name: name.into(), limits: spec.limits, endpoint: Endpoint::new(&spec.base_url, "/v1/systemone", headers, client) }
    }
}

struct Body<'a> {
    model: &'a str,
    request: &'a Request,
}

impl Encode for Body<'_> {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            w.key("model").string(self.model);
            w.key("state").raw(&self.request.state);
            w.key("questions").object(|w| self.request.questions.iter().for_each(|(name, q)| q.encode(w.key(name))));
        });
    }
}

impl Provider for Adapter {
    fn limits(&self) -> Limits {
        self.limits
    }

    fn decide<'a>(&'a self, ctx: &'a CancellationToken, model: &'a str, request: &'a Request) -> BoxFuture<'a, Result<Response, Error>> {
        Box::pin(async move {
            let model_id = format!("{}/{model}", self.name);
            let body = json::marshal(&Body { model, request });
            self.endpoint.post(ctx, &model_id, body, Response::decode, detail).await
        })
    }
}

/// Quotes a provider's error body. TypeSafe and SubQ send "detail" as
/// {error_type, message}, as a list of {loc, msg, type}, or as a string.
fn detail(raw: &Bytes) -> String {
    let mut detail = None;
    let read = json::unmarshal(raw).and_then(|body| {
        json::members(body, &Path::Root(""), "struct", |key, value, _| {
            if json::names(&key, "detail") {
                detail = Some(value);
            }
            Ok(())
        })
    });
    let (Ok(_), Some(detail)) = (read, detail) else { return text(raw).trim().into() };

    let (mut error_type, mut message) = (String::new(), String::new());
    let shaped = json::members(detail, &Path::Root(""), "struct", |key, value, path| {
        if json::names(&key, "error_type") {
            json::string(value, path, "string", &mut error_type)?;
        } else if json::names(&key, "message") {
            json::string(value, path, "string", &mut message)?;
        }
        Ok(())
    });
    if shaped.is_ok() && !error_type.is_empty() {
        // TypeSafe's max_tokens_exceeded has no message.
        return if message.is_empty() { error_type } else { format!("{error_type}: {message}") };
    }
    match detail.kind() {
        Kind::Null => String::new(),
        Kind::String => detail.string().unwrap_or_default(),
        _ => json::compacted(detail),
    }
}
