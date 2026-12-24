//! The management API: read, apply, test and reload the gateway's document
//! ([`Options::manage`](super::Options::manage)). None of it is written to the
//! request log.

use std::net::{IpAddr, SocketAddr};

use bytes::Bytes;
use http::header::{CONTENT_ENCODING, CONTENT_TYPE};
use http::{HeaderMap, Method};
use tokio_util::sync::CancellationToken;

use super::{Response, answer as json_answer, body, header};
use crate::decision::{Encode, encode};
use crate::gateway::{self, Config, Gateway, unknown};
use crate::golang::json::{self, Path, Value, Writer};
use crate::golang::quote;
use crate::router::Attempt;

/// Whether the management API has this route. path is what follows /v1/config,
/// and GET stands for HEAD too.
pub fn serves(method: &str, path: &[&str]) -> bool {
    matches!((method, path), ("GET" | "PUT", []) | ("POST", ["test" | "reload"]))
}

/// Lets a request through only when it comes from a program on this machine that
/// is not a web page (D6, F9): the connection arrived on a loopback address, which
/// keeps out other machines; the Host header names a loopback address or
/// localhost, which keeps out a page that rebinds its own name to 127.0.0.1; and a
/// request other than GET says Content-Type: application/json, which a page cannot
/// send to another origin without asking first, while it can post an empty form to
/// any address. The error is the answer to any other request: 403 forbidden,
/// naming the check.
pub fn local(head: &http::request::Parts, arrived_on: Option<SocketAddr>, host: &str) -> Result<(), Response> {
    if !arrived_on.is_some_and(|addr| loopback(addr.ip())) {
        let at = arrived_on.map_or("an unknown address".into(), |addr| SocketAddr::new(addr.ip().to_canonical(), addr.port()).to_string());
        return Err(forbidden(format!("the management API answers connections to a loopback address; this one arrived on {at}")));
    }
    if !loopback_host(host) {
        return Err(forbidden(format!("the management API answers requests whose Host is a loopback address or localhost; this one names {}", quote(host))));
    }
    let content_type = header(&head.headers, CONTENT_TYPE);
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    if head.method != Method::GET && head.method != Method::HEAD && !media_type.eq_ignore_ascii_case("application/json") {
        return Err(forbidden(format!("a management request other than GET must say Content-Type: application/json; this one says {}", quote(&content_type))));
    }
    Ok(())
}

fn loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// Whether host, a Host header with or without a port, names localhost or a
/// loopback address.
fn loopback_host(host: &str) -> bool {
    let host = split_host_port(host).map_or(host, |(host, _)| host);
    let host = host.strip_prefix('[').unwrap_or(host);
    let host = host.strip_suffix(']').unwrap_or(host);
    host.eq_ignore_ascii_case("localhost") || host.parse().is_ok_and(loopback)
}

/// Splits host:port or [host]:port, as net.SplitHostPort does. None when
/// there is no port or the text is neither.
pub fn split_host_port(text: &str) -> Option<(&str, &str)> {
    let (host, port) = text.rsplit_once(':')?;
    let host = match host.strip_prefix('[') {
        Some(host) => host.strip_suffix(']')?,
        None if host.contains(':') => return None,
        None => host,
    };
    (!host.contains(['[', ']']) && !port.contains(['[', ']'])).then_some((host, port))
}

/// Answers a request that local let through, to a route that serves names.
pub async fn answer<B>(gateway: &Gateway, path: &[&str], method: &str, headers: &HeaderMap, body: B, ctx: &CancellationToken) -> Response
where
    B: http_body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
{
    let result = match (method, path) {
        ("PUT", _) => put_config(gateway, headers, body).await,
        (_, ["test"]) => return test_model(gateway, headers, body, ctx).await.unwrap_or_else(|refusal| refusal),
        (_, ["reload"]) => reload(gateway).await,
        _ => Ok(()),
    };
    match result {
        Ok(()) => json_answer(200, encode(&gateway.config()).into()),
        Err(refusal) => refusal,
    }
}

async fn put_config<B>(gateway: &Gateway, headers: &HeaderMap, body: B) -> Result<(), Response>
where
    B: http_body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
{
    let doc = read_json(headers, body, |value| Config::decode(value, true)).await?;
    gateway.apply(doc).await.map_err(|err| match err {
        gateway::Error { field: Some(field), message } => invalid_config(&field, message),
        gateway::Error { field: None, message } => manage_error(500, "internal", "", format!("saving the config: {message}")),
    })
}

async fn reload(gateway: &Gateway) -> Result<(), Response> {
    // A file that does not read or parse is a config the gateway refused too, so
    // every failure is invalid_config, with the field when known.
    gateway.reload().await.map_err(|err| invalid_config(&err.field.unwrap_or_default(), err.message))
}

/// The answer to POST /v1/config/test: the one attempt.
struct TestResult {
    model: String,
    attempt: Attempt,
}

impl Encode for TestResult {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            w.key("model").string(&self.model);
            w.key("status").int(self.attempt.status.into()); // the provider's; 0 when it sent no response
            if !self.attempt.error.is_empty() {
                w.key("error").string(&self.attempt.error);
            }
            w.key("duration_ms").int(self.attempt.duration.as_millis() as i64);
        });
    }
}

async fn test_model<B>(gateway: &Gateway, headers: &HeaderMap, body: B, ctx: &CancellationToken) -> Result<Response, Response>
where
    B: http_body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
{
    let model = read_json(headers, body, |value| {
        let mut model = String::new();
        json::members(value, &Path::Root(""), "struct", |key, value, path| match json::names(&key, "model") {
            true => json::string(value, path, "string", &mut model),
            false => unknown(&key, true),
        })?;
        Ok(model)
    });
    let model = model.await?;
    let attempt = gateway.test(ctx, &model).await;
    Ok(json_answer(200, encode(&TestResult { model, attempt }).into()))
}

/// Decodes the body, which is one JSON object. decode refuses fields it does not
/// know, as config.toml refuses them. The error is the answer to a body that does
/// not decode.
async fn read_json<B, T>(headers: &HeaderMap, body: B, decode: impl FnOnce(Value<'_>) -> Result<T, String>) -> Result<T, Response>
where
    B: http_body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
{
    let invalid = |message: String| manage_error(422, "invalid_request", "", message);
    let body = body::read(body, &header(headers, CONTENT_ENCODING)).await.map_err(|err| manage_error(err.status, &err.kind, "", err.message))?;
    // null decodes into any value with no error, so check for an object first: a
    // body that is not one would apply as an empty document.
    if !body.trim_ascii_start().starts_with(b"{") {
        return Err(invalid("the body must be one JSON object".into()));
    }
    let read = json::decode(&body).map_err(json::Syntax::decoder).and_then(|(value, rest)| Ok((decode(value)?, rest)));
    match read {
        Err(err) => Err(invalid(format!("the body is not a valid document: {err}"))),
        Ok((_, rest)) if !rest.is_empty() => Err(invalid("the body has more after the document; it must be one JSON object".into())),
        Ok((value, _)) => Ok(value),
    }
}

fn forbidden(message: String) -> Response {
    manage_error(403, "forbidden", "", message)
}

fn invalid_config(field: &str, message: String) -> Response {
    manage_error(422, "invalid_config", field, message)
}

struct ManageError<'a> {
    kind: &'a str,
    field: &'a str,
    message: String,
}

impl Encode for ManageError<'_> {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            w.key("detail").object(|w| {
                w.key("error_type").string(self.kind);
                if !self.field.is_empty() {
                    w.key("field").string(self.field);
                }
                w.key("message").string(&self.message);
            });
        });
    }
}

/// Answers brout's error body. field, when not empty, names the bad field of the
/// document as config.toml spells it, such as "routing[1]".
fn manage_error(status: u16, kind: &str, field: &str, message: String) -> Response {
    json_answer(status, encode(&ManageError { kind, field, message }).into())
}
