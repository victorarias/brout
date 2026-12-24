//! The HTTP call both adapters make: one POST of a JSON body, and one JSON value
//! or an error body back.

use std::error::Error as _;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http::Method;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HOST, HeaderMap, HeaderName, HeaderValue, LOCATION, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TRAILER, TRANSFER_ENCODING, WWW_AUTHENTICATE};
use reqwest::redirect::Policy;
use reqwest::{Client, Proxy, Response, Url};
use tokio_util::sync::CancellationToken;

use super::{Error, Headers, unavailable};
use crate::golang::json::{self, Value};
use crate::golang::proxy::NoProxy;
use crate::golang::{quote, text};

/// A tripwire on how much of a provider's error body brout reads. Error bodies
/// seen from TypeSafe are under 300 bytes, and OpenAI's under 400.
const ERROR_BODY_LIMIT: usize = 1 << 20;

/// How long a connection may take, TLS included. It is what Go's default client
/// gives the connection alone.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The most headers an answer may have. Go's client limits their bytes instead, to
/// 10 MiB, and hyper takes 100 unless told.
const MAX_HEADERS: usize = 4096;

/// The client of a program that has none of its own. It is Go's default client in
/// what a caller can see: HTTPS_PROXY, HTTP_PROXY and NO_PROXY choose a proxy, and
/// a call to this machine never takes one. It follows no redirect: [`post`] does.
pub fn client() -> Result<Client, String> {
    let env = |name: &str| [name.to_string(), name.to_lowercase()].iter().find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()));
    let direct = Arc::new(NoProxy::parse(&env("NO_PROXY").unwrap_or_default()));
    let mut builder = Client::builder().user_agent("brout").no_proxy().connect_timeout(CONNECT_TIMEOUT).http1_max_headers(MAX_HEADERS).redirect(Policy::none());
    for (name, scheme, check) in [("HTTP_PROXY", "http", Proxy::http as fn(String) -> reqwest::Result<Proxy>), ("HTTPS_PROXY", "https", Proxy::https)] {
        if let Some(proxy) = env(name) {
            check(proxy.clone()).map_err(|err| format!("{name}: {}", cause(&err)))?;
            let direct = direct.clone();
            builder = builder.proxy(Proxy::custom(move |url| (url.scheme() == scheme && !direct.matches(url)).then(|| proxy.clone())));
        }
    }
    builder.build().map_err(|err| cause(&err))
}

/// Posts body to url and follows redirects as Go's client does. A secret header goes
/// along only to the host it was for and the hosts under it. The error names the URL
/// that failed.
///
/// client must follow no redirect itself, or it decides what goes along.
pub async fn post(ctx: &CancellationToken, client: &Client, url: &str, mut headers: HeaderMap, body: Vec<u8>) -> Result<Response, String> {
    let failed = |url: &str, why: String| format!("Post {}: {why}", quote(&shown(url)));
    let (mut to, mut method, mut body) = (url.to_string(), Method::POST, Some(Bytes::from(body)));
    for sent in 1.. {
        let mut request = client.request(method.clone(), &to).headers(headers.clone());
        if let Some(body) = &body {
            request = request.body(body.clone());
        }
        let response = until(ctx, async { request.send().await.map_err(|err| cause(&err)) }).await.map_err(|why| failed(&to, why))?;
        let keeps_body = match response.status().as_u16() {
            301..=303 => false,
            307 | 308 => true,
            _ => return Ok(response),
        };
        let location = match response.headers().get(LOCATION) {
            Some(location) if !location.is_empty() => text(location.as_bytes()),
            _ => return Ok(response),
        };
        let next = response.url().join(&location).map_err(|err| failed(&to, format!("failed to parse Location header {}: {err}", quote(&location))))?;
        if sent == MAX_REQUESTS {
            return Err(failed(&location, format!("stopped after {MAX_REQUESTS} redirects")));
        }
        if !keeps_body {
            (method, body) = (Method::GET, None);
            headers.remove(CONTENT_TYPE);
        }
        if !Url::parse(url).is_ok_and(|first| under(&next, &first)) {
            for secret in [AUTHORIZATION, WWW_AUTHENTICATE, COOKIE, PROXY_AUTHORIZATION, PROXY_AUTHENTICATE] {
                headers.remove(secret);
            }
        }
        finish(response);
        to = next.into();
    }
    unreachable!("the loop returns at MAX_REQUESTS")
}

/// The requests one call may take, as Go's client allows.
const MAX_REQUESTS: usize = 10;

/// Whether url is on the host of first, or on one under it.
fn under(url: &Url, first: &Url) -> bool {
    let (Some(host), Some(first)) = (url.host_str(), first.host_str()) else { return false };
    host == first || !host.contains([':', '%']) && host.strip_suffix(first).is_some_and(|rest| rest.ends_with('.'))
}

/// Waits for work, or until ctx is cancelled. The work is then dropped, which closes
/// its connection, so the other side sees the caller go away.
async fn until<T>(ctx: &CancellationToken, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::select! {
        biased;
        result = work => result,
        () = ctx.cancelled() => Err("context canceled".into()),
    }
}

/// The URL without its password, as Go's client names it in an error.
fn shown(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut url) if url.password().is_some() => {
            let _ = url.set_password(Some("***")); // it had one, so it takes one
            url.into()
        }
        _ => url.into(),
    }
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
    /// and explain an error's body. When ctx ends the call after an error's status
    /// arrived, the status still counts.
    pub async fn post<T>(&self, ctx: &CancellationToken, model_id: &str, body: Vec<u8>, decode: impl FnOnce(Value<'_>, &Bytes) -> Result<T, String>, explain: impl FnOnce(&Bytes) -> String) -> Result<T, Error> {
        let sent = async {
            let headers = self.headers.clone().map_err(|why| format!("Post {}: {why}", quote(&shown(&self.url))))?;
            post(ctx, &self.client, &self.url, headers, body).await
        };
        let response = sent.await.map_err(|err| Error::unavailable(format!("{model_id}: {err}")))?;
        let status = response.status().as_u16();
        if status != 200 {
            let raw = read_error(ctx, response).await;
            let message = format!("{model_id} answered {status}: {}", explain(&raw));
            return Err(Error { unavailable: unavailable(status), status, message });
        }
        let answer = async {
            let data = until(ctx, read_value(response)).await?;
            let (value, _) = json::decode(&data).map_err(json::Syntax::decoder)?;
            decode(value, &data)
        };
        answer.await.map_err(|err| Error::unavailable(format!("{model_id} answered 200 with a body brout cannot read: {err}")))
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

/// Reads an error body up to the limit. What arrived before a failure, or before
/// ctx ended, counts.
async fn read_error(ctx: &CancellationToken, mut response: Response) -> Bytes {
    let mut data = BytesMut::new();
    while data.len() < ERROR_BODY_LIMIT {
        match until(ctx, async { response.chunk().await.map_err(|err| cause(&err)) }).await {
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
                    finish(response);
                    return Ok(data.freeze());
                }
            }
            Ok(None) => return Ok(data.freeze()),
            Err(err) => return Err(cause(&err)),
        }
    }
}

/// Reads what is left of an answer that brout has read enough of, so that its
/// connection can take the next call. Its task ends after what Go's client allows:
/// 50 ms, or 256 KiB.
fn finish(mut response: Response) {
    let rest = async move {
        let mut left = 256usize << 10;
        while let Ok(Some(chunk)) = response.chunk().await {
            left = left.saturating_sub(chunk.len());
            if left == 0 {
                break;
            }
        }
    };
    tokio::spawn(tokio::time::timeout(Duration::from_millis(50), rest));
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
