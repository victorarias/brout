//! brout's HTTP surface: POST /v1/systemone and GET /v1/models, and with
//! [`Options::manage`] the management API under /v1/config. brout serve runs it,
//! and a program that embeds brout can serve it on its own listener, with a
//! router or a gateway as the decider: accept a connection, and give it to
//! [`Server::serve`].
//!
//! The decision API has no authentication, so bind it to loopback. The management
//! API answers only requests from this machine that a web page cannot send.

mod body;
mod manage;
mod route;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::header::{CONTENT_ENCODING, CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::Full;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub use body::BODY_LIMIT;
pub use manage::split_host_port;

use crate::BoxFuture;
use crate::decision::{self, Encode, Error, Request, encode, parse};
use crate::gateway::Gateway;
use crate::golang::json::{self, Writer};
use crate::golang::{text, utc};
use crate::router::{Attempt, Decided, Router};

/// Answers requests: a [`Router`], or a [`Gateway`], whose router can change
/// between requests.
pub trait Decider: Send + Sync {
    fn decide<'a>(&'a self, ctx: &'a CancellationToken, request: &'a Request) -> BoxFuture<'a, Decided>;
    fn routing(&self) -> Vec<String>;
}

impl Decider for Router {
    fn decide<'a>(&'a self, ctx: &'a CancellationToken, request: &'a Request) -> BoxFuture<'a, Decided> {
        Box::pin(self.decide(ctx, request))
    }

    fn routing(&self) -> Vec<String> {
        self.routing().to_vec()
    }
}

impl Decider for Gateway {
    fn decide<'a>(&'a self, ctx: &'a CancellationToken, request: &'a Request) -> BoxFuture<'a, Decided> {
        Box::pin(self.decide(ctx, request))
    }

    fn routing(&self) -> Vec<String> {
        self.routing()
    }
}

/// One finished request to POST /v1/systemone, handed to [`Options::finish`] once
/// the outcome is known and before the response is written.
#[derive(Clone, Debug)]
pub struct Exchange {
    pub id: String,
    pub start: SystemTime,
    pub duration: Duration,
    /// "auto" for an auto request; "" when the body did not parse.
    pub requested_model: String,
    /// The decompressed body; None when it could not be read.
    pub request: Option<Bytes>,
    /// The status brout answered with.
    pub status: u16,
    /// The body brout answered with, answer or error.
    pub response: Bytes,
    /// The model id that answered; "" when none did.
    pub model: String,
    pub attempts: Vec<Attempt>,
    /// The Brout-Replay-Of header: the id brout replay replays; "" otherwise.
    pub replay_of: String,
}

/// Takes one line of text for a person, without its newline.
pub type PrintLine = Arc<dyn Fn(&str) + Send + Sync>;

/// Configures a [`Server`].
#[derive(Clone)]
pub struct Options {
    pub router: Arc<dyn Decider>,
    /// Serves GET and PUT /v1/config, POST /v1/config/test and
    /// /v1/config/reload; None serves the decision API alone.
    pub manage: Option<Arc<Gateway>>,
    /// The clock for request ids and durations.
    pub now: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    /// Receives each failover line, without its newline.
    pub failover: Option<PrintLine>,
    /// Receives every request to POST /v1/systemone. The response waits for it.
    pub finish: Option<Arc<dyn Fn(Exchange) -> BoxFuture<'static, ()> + Send + Sync>>,
}

impl Options {
    /// The decision API of router alone, on the wall clock.
    pub fn new(router: Arc<dyn Decider>) -> Options {
        Options { router, manage: None, now: Arc::new(SystemTime::now), failover: None, finish: None }
    }
}

/// How long the connections of a server live.
#[derive(Clone, Default)]
pub struct Life {
    /// Cancel it to end each connection after the answer it is working on.
    pub stopping: CancellationToken,
    /// Cancel it to end the requests in flight too, as when their callers go
    /// away.
    pub ended: CancellationToken,
    /// Holds the task of each request. Wait on it to know that every request
    /// has finished, its [`Options::finish`] included.
    pub requests: TaskTracker,
}

pub(crate) type Response = http::Response<Full<Bytes>>;

/// Answers brout's HTTP requests.
pub struct Server {
    options: Options,
}

const REQUEST_ID: HeaderName = HeaderName::from_static("brout-request-id");
const REPLAY_OF: HeaderName = HeaderName::from_static("brout-replay-of");
const JSON: HeaderValue = HeaderValue::from_static("application/json");

/// How long a stopping server waits for the first request of a new connection, as
/// Go's Shutdown does.
const FIRST_REQUEST: Duration = Duration::from_secs(5);

impl Server {
    /// Serves POST /v1/systemone, GET /v1/models, the management API when options
    /// has a gateway for it, and an error body for every other path. Every answer
    /// has a Brout-Request-Id header.
    pub fn new(options: Options) -> Server {
        Server { options }
    }

    /// Serves HTTP/1 on one connection until it closes or life ends it. local is
    /// the address it arrived on.
    ///
    /// Each request runs in a task of its own on life.requests. When its caller
    /// goes away the request is cancelled, not dropped, so it still finishes and
    /// reaches the request log, with status 499.
    pub async fn serve(self: Arc<Self>, stream: impl AsyncRead + AsyncWrite + Unpin, local: SocketAddr, life: Life) {
        let (opened, asked) = (tokio::time::Instant::now(), AtomicBool::new(false));
        let service = hyper::service::service_fn(|request: http::Request<hyper::body::Incoming>| {
            asked.store(true, Ordering::Relaxed);
            let (server, ctx) = (self.clone(), life.ended.child_token());
            // hyper drops this future when the caller goes away.
            let gone = ctx.clone().drop_guard();
            let (send, answer) = oneshot::channel();
            life.requests.spawn(async move {
                let response = server.handle(request, Some(local), &ctx).await;
                let _ = send.send(response); // fails when the caller is gone
            });
            async move {
                let response = answer.await; // fails when the handler panicked, which closes the connection
                gone.disarm();
                response
            }
        });
        let connection = hyper::server::conn::http1::Builder::new().header_read_timeout(None).serve_connection(TokioIo::new(stream), service);
        let mut connection = std::pin::pin!(connection);
        // An error is the caller's: it went away, or sent what is not HTTP.
        tokio::select! {
            _ = &mut connection => return,
            () = life.stopping.cancelled() => connection.as_mut().graceful_shutdown(),
            () = life.ended.cancelled() => return,
        }
        let silent = async {
            tokio::time::sleep_until(opened + FIRST_REQUEST).await;
            if asked.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = connection => {}
            () = silent => {}
            () = life.ended.cancelled() => {}
        }
    }

    /// Answers one request. local is the address its connection arrived on, which
    /// the management API needs. Cancel ctx when the caller goes away.
    pub async fn handle<B>(&self, request: http::Request<B>, local: Option<SocketAddr>, ctx: &CancellationToken) -> http::Response<Full<Bytes>>
    where
        B: http_body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
    {
        let (head, body) = request.into_parts();
        let target = match route::target(&head) {
            Ok(target) => target,
            Err(response) => return response,
        };
        let id = self.request_id();
        let mut response = self.route(&head, target, body, local, &id, ctx).await;
        if let Ok(id) = HeaderValue::from_str(&id) {
            response.headers_mut().insert(REQUEST_ID, id);
        }
        response
    }

    async fn route<B>(&self, head: &http::request::Parts, target: route::Target, body: B, local: Option<SocketAddr>, id: &str, ctx: &CancellationToken) -> Response
    where
        B: http_body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
    {
        let path = match target {
            route::Target::Path(path) => path,
            route::Target::Answered(response) => return response,
        };
        // A route for GET also answers HEAD, whose body hyper leaves out.
        let method = if head.method == Method::HEAD { &Method::GET } else { &head.method };
        let manage = self.options.manage.as_deref();
        let segments: Vec<&str> = path.segments.iter().map(String::as_str).collect();
        match (method.as_str(), segments.as_slice(), manage) {
            ("POST", ["v1", "systemone"], _) => self.system_one(&head.headers, body, id, ctx).await,
            ("GET", ["v1", "models"], _) => self.models(),
            (method, ["v1", "config", rest @ ..], Some(gateway)) if manage::serves(method, rest) => {
                match manage::local(head, local, &target_host(head)) {
                    Ok(()) => manage::answer(gateway, rest, method, &head.headers, body, ctx).await,
                    Err(refusal) => refusal,
                }
            }
            _ => self.not_found(&head.method, &path.text),
        }
    }

    async fn system_one<B>(&self, headers: &HeaderMap, body: B, id: &str, ctx: &CancellationToken) -> Response
    where
        B: http_body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
    {
        let mut exchange = Exchange {
            id: id.into(),
            start: (self.options.now)(),
            duration: Duration::ZERO,
            requested_model: String::new(),
            request: None,
            status: 200,
            response: Bytes::new(),
            model: String::new(),
            attempts: Vec::new(),
            replay_of: header(headers, REPLAY_OF),
        };
        let result = self.decide(headers, body, ctx, &mut exchange).await;
        exchange.response = match result {
            Ok(response) => {
                exchange.model = response.model.clone();
                encode(&response).into()
            }
            Err(err) => {
                exchange.status = err.status;
                encode(&err).into()
            }
        };
        exchange.duration = (self.options.now)().duration_since(exchange.start).unwrap_or_default();
        let (status, body) = (exchange.status, exchange.response.clone());
        if let Some(finish) = &self.options.finish {
            finish(exchange).await;
        }
        answer(status, body)
    }

    async fn decide<B>(&self, headers: &HeaderMap, body: B, ctx: &CancellationToken, exchange: &mut Exchange) -> Result<decision::Response, Error>
    where
        B: http_body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
    {
        let body = body::read(body, &header(headers, CONTENT_ENCODING)).await?;
        exchange.request = Some(body.clone());
        let request = parse(&body)?;
        let auto = request.model.is_empty();
        exchange.requested_model = if auto { "auto".into() } else { request.model.clone() };
        let (result, attempts) = self.options.router.decide(ctx, &request).await;
        if auto {
            self.print_failovers(&exchange.id, &attempts, matches!(&result, Err(err) if err.kind == "unavailable"));
        }
        exchange.attempts = attempts;
        result
    }

    /// Prints a line for every failover of an auto request (D8). all_failed
    /// reports that the last attempt failed over too.
    fn print_failovers(&self, id: &str, attempts: &[Attempt], all_failed: bool) {
        let Some(print) = &self.options.failover else { return };
        for (i, a) in attempts.iter().enumerate() {
            let next = match attempts.get(i + 1) {
                Some(next) => format!("trying {}", next.model),
                None if all_failed => "no models left".into(),
                None => return,
            };
            let status = if a.status == 0 { "no response".into() } else { a.status.to_string() };
            print(&format!("{id} {} unavailable ({status}); {next}", a.model));
        }
    }

    fn models(&self) -> Response {
        let mut body = json::marshal(&Models(self.options.router.routing()));
        body.push(b'\n');
        answer(200, body.into())
    }

    fn not_found(&self, method: &Method, path: &str) -> Response {
        let serves = match self.options.manage {
            None => "POST /v1/systemone and GET /v1/models",
            Some(_) => "POST /v1/systemone, GET /v1/models, GET and PUT /v1/config, POST /v1/config/test and POST /v1/config/reload",
        };
        let err = Error::new(404, "not_found", format!("brout has no {method} {path}; it serves {serves}"));
        answer(404, encode(&err).into())
    }

    /// An id that starts with its UTC day, such as 20261025-153012-7f3a9c.
    fn request_id(&self) -> String {
        let at = utc((self.options.now)());
        let mut random = [0; 3];
        // With no random bytes the id is still unique to its second, and the
        // system that has none has worse trouble.
        let _ = getrandom::fill(&mut random);
        let [a, b, c] = random;
        format!("{:04}{:02}{:02}-{:02}{:02}{:02}-{a:02x}{b:02x}{c:02x}", at.year, at.month, at.day, at.hour, at.minute, at.second)
    }
}

struct Models(Vec<String>);

impl Encode for Models {
    fn encode(&self, w: &mut Writer) {
        let model = |w: &mut Writer, name: &str, description: String| {
            w.object(|w| {
                w.key("name").string(name);
                w.key("description").string(&description);
            });
        };
        w.object(|w| {
            w.key("models").array(|w| {
                model(w, "auto", format!("tries the routing list in order: {}", self.0.join(", ")));
                for (i, id) in self.0.iter().enumerate() {
                    model(w, id, format!("routing {}", i + 1));
                }
            });
        });
    }
}

/// A JSON answer.
fn answer(status: u16, body: Bytes) -> Response {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    // A provider can refuse with a 304, which has no body for a type to describe.
    if status != 304 {
        response.headers_mut().insert(CONTENT_TYPE, JSON);
    }
    response
}

/// The first value of a header, or "".
fn header(headers: &HeaderMap, name: HeaderName) -> String {
    headers.get(name).map(|value| text(value.as_bytes())).unwrap_or_default()
}

/// The host a request names: its URL's when that has one, or its Host header.
fn target_host(head: &http::request::Parts) -> String {
    match head.uri.authority() {
        Some(authority) => authority.to_string(),
        None => header(&head.headers, http::header::HOST),
    }
}
