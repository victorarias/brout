//! The HTTP call both adapters make: one POST of a JSON body, and one JSON value
//! or an error body back.

use std::error::Error as _;

use bytes::{Bytes, BytesMut};
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderMap, HeaderName, HeaderValue, TRAILER, TRANSFER_ENCODING};
use reqwest::{Client, NoProxy, Proxy, Response, Url};
use tokio_util::sync::CancellationToken;

use super::{Error, Headers, unavailable};
use crate::golang::json::{self, Value};
use crate::golang::quote;

/// A tripwire on how much of a provider's error body brout reads. Error bodies
/// seen from TypeSafe are under 300 bytes, and OpenAI's under 400.
const ERROR_BODY_LIMIT: usize = 1 << 20;

/// The client of a program that has none of its own. It is Go's default client in
/// what a caller can see: HTTPS_PROXY, HTTP_PROXY and NO_PROXY choose a proxy, and
/// a call to this machine never takes one.
pub fn client() -> Result<Client, String> {
    let env = |name: &str| [name.to_string(), name.to_lowercase()].iter().find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()));
    let direct = format!("localhost,127.0.0.0/8,::1,{}", env("NO_PROXY").unwrap_or_default());
    let mut builder = Client::builder().user_agent("brout").no_proxy();
    for (name, proxy) in [("HTTP_PROXY", Proxy::http as fn(String) -> reqwest::Result<Proxy>), ("HTTPS_PROXY", Proxy::https)] {
        if let Some(url) = env(name) {
            let proxy = proxy(url).map_err(|err| format!("{name}: {}", cause(&err)))?;
            builder = builder.proxy(proxy.no_proxy(NoProxy::from_string(&direct)));
        }
    }
    builder.build().map_err(|err| cause(&err))
}

/// Where an adapter's calls go, and what they carry.
pub struct Endpoint {
    url: String,
    /// The headers, or why no request can carry them.
    headers: Result<HeaderMap, String>,
    client: Client,
}

impl Endpoint {
    pub fn new(base_url: &str, path: &str, headers: &Headers, client: Client) -> Endpoint {
        Endpoint { url: format!("{}{path}", base_url.trim_end_matches('/')), headers: header_map(headers), client }
    }

    /// Posts body and reads the answer to it: decode takes a 200's JSON value,
    /// and explain an error's body.
    pub async fn post<T>(&self, ctx: &CancellationToken, model_id: &str, body: Vec<u8>, decode: impl FnOnce(Value<'_>, &Bytes) -> Result<T, String>, explain: impl FnOnce(&Bytes) -> String) -> Result<T, Error> {
        let call = async {
            let response = self.send(body).await.map_err(|err| Error::unavailable(format!("{model_id}: Post {}: {err}", quote(&self.shown()))))?;
            let status = response.status().as_u16();
            if status != 200 {
                let raw = read_error(response).await;
                let message = format!("{model_id} answered {status}: {}", explain(&raw));
                return Err(Error { unavailable: unavailable(status), status, message });
            }
            let answer = async {
                let data = read_value(response).await?;
                let (value, _) = json::decode(&data).map_err(json::Syntax::decoder)?;
                decode(value, &data)
            };
            answer.await.map_err(|err| Error::unavailable(format!("{model_id} answered 200 with a body brout cannot read: {err}")))
        };
        // Dropping the call closes its connection, so the provider sees the
        // caller go away.
        tokio::select! {
            biased;
            result = call => result,
            () = ctx.cancelled() => Err(Error::unavailable(format!("{model_id}: Post {}: context canceled", quote(&self.shown())))),
        }
    }

    async fn send(&self, body: Vec<u8>) -> Result<Response, String> {
        let headers = self.headers.clone()?;
        self.client.post(&self.url).headers(headers).body(body).send().await.map_err(|err| cause(&err))
    }

    /// The URL without its password, as Go's client names it in an error.
    fn shown(&self) -> String {
        match Url::parse(&self.url) {
            Ok(mut url) if url.password().is_some() => {
                let _ = url.set_password(Some("xxxxx")); // it had one, so it takes one
                url.into()
            }
            _ => self.url.clone(),
        }
    }
}

/// Makes the headers of a request as Go's client sends them: values without the
/// space around them, and without the ones that belong to the connection.
fn header_map(headers: &Headers) -> Result<HeaderMap, String> {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let key = HeaderName::from_bytes(name.as_bytes()).map_err(|_| format!("net/http: invalid header field name {}", quote(name)))?;
        // The value can be a secret, so the error does not show it, as Go's does not.
        let value = HeaderValue::from_str(value.trim_matches([' ', '\t'])).map_err(|_| format!("net/http: invalid header field value for {}", quote(name)))?;
        if ![HOST, CONTENT_LENGTH, TRANSFER_ENCODING, TRAILER].contains(&key) {
            out.insert(key, value);
        }
    }
    out.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Ok(out)
}

/// What stopped a request: reqwest's own text names only the step.
pub fn cause(err: &reqwest::Error) -> String {
    let mut parts = Vec::new();
    let mut at = err.source();
    while let Some(err) = at {
        parts.push(err.to_string());
        at = err.source();
    }
    if parts.is_empty() { err.to_string() } else { parts.join(": ") }
}

/// Reads an error body up to the limit. What arrived before a failure counts.
async fn read_error(mut response: Response) -> Bytes {
    let mut data = BytesMut::new();
    while data.len() < ERROR_BODY_LIMIT {
        match response.chunk().await {
            Ok(Some(chunk)) => data.extend_from_slice(&chunk),
            Ok(None) | Err(_) => break,
        }
    }
    data.truncate(ERROR_BODY_LIMIT);
    data.freeze()
}

/// Reads until the body holds one whole object or array, or ends. A provider
/// that keeps its connection open after the answer does not hold it up.
async fn read_value(mut response: Response) -> Result<Bytes, String> {
    let mut data = BytesMut::new();
    let mut end = ValueEnd::default();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                data.extend_from_slice(&chunk);
                if end.reached(&chunk) {
                    return Ok(data.freeze());
                }
            }
            Ok(None) => return Ok(data.freeze()),
            Err(err) => return Err(cause(&err)),
        }
    }
}

/// Finds where the first value of a body ends, if it is an object or an array.
/// It does not check the value.
#[derive(Default)]
struct ValueEnd {
    depth: usize,
    string: bool,
    escaped: bool,
}

impl ValueEnd {
    fn reached(&mut self, chunk: &[u8]) -> bool {
        chunk.iter().any(|c| {
            if self.string {
                match c {
                    _ if self.escaped => self.escaped = false,
                    b'\\' => self.escaped = true,
                    b'"' => self.string = false,
                    _ => {}
                }
                return false;
            }
            match c {
                b'"' => self.string = true,
                b'{' | b'[' => self.depth += 1,
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    return self.depth == 0;
                }
                _ => {}
            }
            false
        })
    }
}
