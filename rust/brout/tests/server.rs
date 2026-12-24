//! server/server_test.go, converted.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use brout::gateway;
use brout::provider::systemone::{self, Adapter, SUB_Q, TYPE_SAFE};
use brout::provider::{Headers, Provider as Api};
use brout::router::{Attempt, Clock, RealClock, Router, STATUS_CANCELED};
use brout::server::{BODY_LIMIT, Exchange, Life, Options, Server};
use serde_json::{Value, json};
use support::{Does, FakeClock, Message, Provider, answer, answers, call, floats, is_request_id, post, provider, serve};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

mod support;

/// A request with one question of each type, as TypeSafe's docs show them.
fn request(model: Option<Value>) -> Vec<u8> {
    let model = model.map(|model| format!("\"model\": {model},")).unwrap_or_default();
    format!(
        r#"{{
  {model}
  "state": "The user wrote: I love this product, it works great!",
  "questions": {{
    "positive": {{"type": "noul", "instructions": "Is the user happy?"}},
    "topic": {{"type": "choice", "instructions": "Topic?", "criteria": {{"praise": "praising", "complaint": null}}}},
    "stars": {{"type": "score", "instructions": "How satisfied?", "criteria": ["not", "somewhat", "very"]}}
  }}
}}"#
    )
    .into()
}

/// The answer TypeSafe gave live to these questions on 2026-10-25.
const LIVE_ANSWER: &str = r#"{"model":"jev-1.14.0","answers":{"positive":{"type":"noul","noul":0.98},"topic":{"type":"choice","choice":"praise","confidence":1.0,"probabilities":{"praise":1.0,"complaint":0.0}},"stars":{"type":"score","score":2.0,"confidence":1.0,"legend":{"0":"not","1":"somewhat","2":"very"},"probabilities":{"0":0.0,"1":0.0,"2":1.0}}},"usage":{"input_tokens":360,"output_tokens":64}}"#;

struct Brout {
    address: String,
    finished: Mutex<mpsc::UnboundedReceiver<Exchange>>,
    failovers: Arc<Mutex<Vec<String>>>,
}

impl Brout {
    async fn post(&self, body: &[u8]) -> Message {
        post(&self.address, body).await
    }

    /// The exchanges finished since the last look.
    fn exchanges(&self) -> Vec<Exchange> {
        let mut finished = self.finished.lock().unwrap();
        std::iter::from_fn(|| finished.try_recv().ok()).collect()
    }

    fn failovers(&self) -> String {
        self.failovers.lock().unwrap().join("\n")
    }
}

fn bearer(key: &str) -> Headers {
    [("Authorization".to_string(), format!("Bearer {key}"))].into()
}

fn system_one(name: &str, spec: systemone::Spec, provider: &Provider) -> (String, Arc<dyn Api>) {
    let spec = systemone::Spec { base_url: provider.url.clone().into(), ..spec };
    (name.into(), Arc::new(Adapter::new(name, spec, &bearer(&format!("key-{name}")), reqwest::Client::new())))
}

/// brout with TypeSafe and SubQ; None leaves one unconfigured.
async fn brout(typesafe: Option<&Provider>, subq: Option<&Provider>, routing: &[&str]) -> Brout {
    brout_with(typesafe, subq, routing, FakeClock::new()).await
}

async fn brout_with(typesafe: Option<&Provider>, subq: Option<&Provider>, routing: &[&str], clock: Arc<FakeClock>) -> Brout {
    let typesafe = typesafe.map(|p| system_one("typesafe", TYPE_SAFE, p));
    let providers: BTreeMap<_, _> = typesafe.into_iter().chain(subq.map(|p| system_one("subq", SUB_Q, p))).collect();
    let router = Router::new(providers, routing.iter().map(|id| id.to_string()).collect(), Duration::from_secs(4), clock.clone());
    let mut options = Options::new(Arc::new(router));
    let now = clock.clone();
    options.now = Arc::new(move || now.now());
    let failovers = Arc::new(Mutex::new(Vec::new()));
    let lines = failovers.clone();
    options.failover = Some(Arc::new(move |line| lines.lock().unwrap().push(line.to_string())));
    let (send, finished) = mpsc::unbounded_channel();
    options.finish = Some(Arc::new(move |exchange| {
        let _ = send.send(exchange);
        Box::pin(async {})
    }));
    Brout { address: serve(Server::new(options)).await, finished: Mutex::new(finished), failovers }
}

const SECOND: &str = "20261025-153012";

#[tokio::test]
async fn named_model_answers() {
    let typesafe = provider(|_| answer(200, LIVE_ANSWER)).await;
    let subq = provider(answers("subq-snap-1.1")).await;
    let b = brout(Some(&typesafe), Some(&subq), &["subq/subq-snap-1.1"]).await;

    let body = request(Some(json!("typesafe/jev-latest")));
    let r = b.post(&body).await;
    assert_eq!(r.status(), 200, "{}", r.text());
    let id = r.header("Brout-Request-Id");
    assert!(is_request_id(id, SECOND), "{id}");
    let want: Value = serde_json::from_str(&LIVE_ANSWER.replace("\"jev-1.14.0\"", "\"typesafe/jev-1.14.0\"")).unwrap();
    assert_eq!(floats(r.json()), floats(want));

    let calls = typesafe.calls();
    assert_eq!((calls.len(), subq.calls().len()), (1, 0));
    assert_eq!(calls[0].header("Authorization"), "Bearer key-typesafe");
    let sent = calls[0].text();
    for part in [
        r#""model":"jev-latest""#,
        r#""state":"The user wrote: I love this product, it works great!""#,
        r#""criteria":{"praise":"praising","complaint":null}"#, // choices keep their order
        r#""criteria":["not","somewhat","very"]"#,
    ] {
        assert!(sent.contains(part), "sent body lacks {part}:\n{sent}");
    }

    let exchanges = b.exchanges();
    let [e] = exchanges.as_slice() else { panic!("{exchanges:?}") };
    assert_eq!((e.id.as_str(), e.requested_model.as_str(), e.model.as_str(), e.status), (id, "typesafe/jev-latest", "typesafe/jev-1.14.0", 200));
    assert_eq!((&e.response[..], e.request.as_deref()), (&r.body[..], Some(&body[..])));
    assert_eq!(e.attempts, [Attempt { model: "typesafe/jev-latest".into(), status: 200, ..Attempt::default() }]);
}

#[tokio::test]
async fn auto_request_uses_routing_list() {
    for model in [None, Some(json!("auto")), Some(json!(null))] {
        let typesafe = provider(answers("jev-1.14.0")).await;
        let subq = provider(answers("subq-snap-1.1")).await;
        let b = brout(Some(&typesafe), Some(&subq), &["subq/subq-snap-1.1", "typesafe/jev-latest"]).await;

        let r = b.post(&request(model.clone())).await;
        assert_eq!((r.status(), &r.json()["model"]), (200, &json!("subq/subq-snap-1.1")), "{model:?}");
        let calls = subq.calls();
        assert_eq!((calls.len(), typesafe.calls().len()), (1, 0), "{model:?}");
        assert_eq!(calls[0].header("Authorization"), "Bearer key-subq");
        assert!(calls[0].text().contains(r#""model":"subq-snap-1.1""#), "{}", calls[0].text());
        assert_eq!(b.exchanges()[0].requested_model, "auto");
        assert_eq!(b.failovers(), "");
    }
}

/// One row of the error_type table.
struct Case {
    name: &'static str,
    body: Vec<u8>,
    encoding: Option<&'static str>,
    /// What typesafe does; it answers when None.
    typesafe: Option<Does>,
    subq: Option<Does>,
    routing: &'static [&'static str],
    status: u16,
    kind: &'static str,
    message: String,
    /// typesafe is called.
    reaches: bool,
    /// The failover lines, after the request id.
    failovers: &'static [&'static str],
}

fn case(name: &'static str, body: impl Into<Vec<u8>>, status: u16, kind: &'static str, message: impl Into<String>) -> Case {
    Case { name, body: body.into(), encoding: None, typesafe: None, subq: None, routing: &["typesafe/jev-latest"], status, kind, message: message.into(), reaches: false, failovers: &[] }
}

/// A case whose request names TypeSafe, which does this with it.
fn upstream(name: &'static str, does: Does, status: u16, kind: &'static str, message: &str) -> Case {
    Case { typesafe: Some(does), reaches: true, ..case(name, request(Some(json!("typesafe/jev-latest"))), status, kind, message) }
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    out.write_all(data).unwrap();
    out.finish().unwrap()
}

/// A gzip body that decompresses past the limit: one 1 MiB gzip member repeated,
/// which gzip readers decode as one stream.
fn too_large() -> Vec<u8> {
    gzip(&vec![b'a'; 1 << 20]).repeat((BODY_LIMIT >> 20) + 1)
}

/// Covers every row of the error_type table.
#[tokio::test]
async fn errors() {
    let questions: Vec<String> = (0..130).map(|i| format!(r#""q{i}": {{"type": "noul", "instructions": "?"}}"#)).collect();
    let many = format!(r#"{{"model": "subq/subq-snap-1.1", "state": "x", "questions": {{{}}}}}"#, questions.join(","));
    let long = "n".repeat(101);
    let named = format!(r#"{{"model": "subq/subq-snap-1.1", "state": "x", "questions": {{"{long}": {{"type": "noul", "instructions": "?"}}}}}}"#);
    let cases = [
        case("malformed JSON", r#"{"state": "#, 422, "invalid_request", "not a JSON object"),
        case("not an object", "[1]", 422, "invalid_request", "not a JSON object"),
        case("unknown field", r#"{"state": "x", "questions": {}, "temperature": 1}"#, 422, "invalid_request", r#"unknown field "temperature""#),
        case("missing state", r#"{"questions": {"a": {"type": "noul"}}}"#, 422, "invalid_request", "state is required"),
        case("number state", r#"{"state": 3, "questions": {}}"#, 422, "invalid_request", "state must be a string, object or array"),
        case("bad question type", r#"{"state": "x", "questions": {"a": {"type": "rank"}}}"#, 422, "invalid_request", r#"question "a" has type "rank""#),
        case("unknown question field", r#"{"state": "x", "questions": {"a": {"type": "noul", "weight": 2}}}"#, 422, "invalid_request", r#"question "a" has unknown field "weight""#),
        case("choice without criteria", r#"{"state": "x", "questions": {"a": {"type": "choice"}}}"#, 422, "invalid_request", r#"choice question "a""#),
        case("noul with other criteria", r#"{"state": "x", "questions": {"a": {"type": "noul", "criteria": {"maybe": "?"}}}}"#, 422, "invalid_request", r#"criteria has "maybe""#),
        Case { encoding: Some("gzip"), ..case("bad gzip", "not gzip", 422, "invalid_request", "not valid gzip") },
        Case { encoding: Some("br"), ..case("unsupported encoding", "x", 415, "invalid_request", r#"Content-Encoding "br""#) },
        case("assets", r#"{"state": "x", "questions": {}, "assets": {}}"#, 422, "unsupported", r#""assets""#),
        case("images", r#"{"state": "x", "questions": {}, "images": []}"#, 422, "unsupported", r#""images""#),
        case("box", r#"{"state": "x", "questions": {"where": {"type": "box", "instructions": "?"}}}"#, 422, "unsupported", r#"question "where" is a box"#),
        case("bare model name", request(Some(json!("jev-latest"))), 422, "unknown_model", "subq/jev-latest or typesafe/jev-latest"),
        case("unconfigured provider", request(Some(json!("openai/gpt-6-luna"))), 422, "unknown_model", r#"provider "openai", which is not configured; configured providers: subq, typesafe"#),
        case("limit", many, 422, "limit", "subq/subq-snap-1.1 accepts at most 128 questions; the request has 130"),
        Case {
            routing: &["typesafe/jev-latest", "subq/subq-snap-1.1"],
            ..case(
                "no model fits",
                r#"{"state": "x", "questions": {"s": {"type": "score", "criteria": [0,1,2,3,4,5,6,7,8,9,10]}}}"#,
                422,
                "no_model_fits",
                r#"typesafe/jev-latest accepts at most 10 score levels; question "s" has 11; subq/subq-snap-1.1 accepts at most 10 score levels; question "s" has 11"#,
            )
        },
        upstream("rejected", answer(400, r#"{"detail":{"error_type":"api_usage_error","message":"Invalid request."}}"#), 400, "rejected", "typesafe/jev-latest answered 400: api_usage_error: Invalid request."),
        upstream("rejected for too many tokens", answer(400, r#"{"detail":{"error_type":"max_tokens_exceeded"}}"#), 400, "rejected", "typesafe/jev-latest answered 400: max_tokens_exceeded"),
        upstream(
            "rejected with a detail list",
            answer(422, r#"{"detail":[{"type":"missing","loc":["body","state"],"msg":"Field required"}]}"#),
            422,
            "rejected",
            r#"typesafe/jev-latest answered 422: [{"type":"missing","loc":["body","state"],"msg":"Field required"}]"#,
        ),
        upstream("named model unavailable", answer(529, r#"{"detail":"overloaded"}"#), 529, "unavailable", "typesafe/jev-latest answered 529: overloaded"),
        upstream("named model connection closed", Does::HangUp, 502, "unavailable", "typesafe/jev-latest: "),
        upstream("named model timeout", Does::Block, 504, "unavailable", "typesafe/jev-latest did not answer within 4s"),
        Case {
            body: request(None),
            routing: &["typesafe/jev-latest", "subq/subq-snap-1.1"],
            subq: Some(answer(429, r#"{"detail":{"error_type":"rate_limit_error","message":"slow down"}}"#)),
            failovers: &["typesafe/jev-latest unavailable (503); trying subq/subq-snap-1.1", "subq/subq-snap-1.1 unavailable (429); no models left"],
            ..upstream(
                "every routing model unavailable",
                answer(503, r#"{"detail":"down"}"#),
                503,
                "unavailable",
                "every model in the routing list was unavailable: typesafe/jev-latest answered 503: down; subq/subq-snap-1.1 answered 429: rate_limit_error: slow down",
            )
        },
        Case { encoding: Some("gzip"), ..case("body too large", too_large(), 413, "body_too_large", "up to 67108864 bytes (64 MiB)") },
        case("question name over the limit", named, 422, "limit", format!("subq/subq-snap-1.1 accepts question names of at most 100 characters; question \"{long}\" has 101")),
    ];
    for c in cases {
        let clock = FakeClock::new();
        let typesafe = provider(does(c.typesafe, "jev-1.14.0", clock.clone())).await;
        let subq = provider(does(c.subq, "subq-snap-1.1", clock.clone())).await;
        let b = brout_with(Some(&typesafe), Some(&subq), c.routing, clock).await;

        let headers: Vec<_> = c.encoding.map(|encoding| ("Content-Encoding", encoding)).into_iter().collect();
        let r = call(&b.address, "POST", "/v1/systemone", &headers, &c.body).await;
        let (kind, message) = r.error();
        assert_eq!((r.status(), kind.as_str()), (c.status, c.kind), "{}: {message}", c.name);
        assert!(message.contains(&c.message), "{}: {message}\nwant {}", c.name, c.message);
        assert!(is_request_id(r.header("Brout-Request-Id"), SECOND), "{}", c.name);
        assert_eq!(!typesafe.calls().is_empty(), c.reaches, "{}", c.name);
        let exchanges = b.exchanges();
        let [e] = exchanges.as_slice() else { panic!("{}: {exchanges:?}", c.name) };
        assert_eq!((e.status, &e.response[..]), (c.status, &r.body[..]), "{}", c.name);
        let want: Vec<String> = c.failovers.iter().map(|line| format!("{} {line}", e.id)).collect();
        assert_eq!(b.failovers(), want.join("\n"), "{}", c.name);
    }
}

/// Does this, or answers as model. A call that is never answered ends the attempt
/// timeout.
fn does(does: Option<Does>, model: &str, clock: Arc<FakeClock>) -> impl Fn(&Message) -> Does + Send + Sync + use<> {
    let answers = answers(model);
    move |call| {
        if matches!(does, Some(Does::Block)) {
            clock.fire();
        }
        does.clone().unwrap_or_else(|| answers(call))
    }
}

/// Sends an auto request on to the next model for each unavailable outcome (D8).
#[tokio::test]
async fn failover() {
    let without = |part: &str, with: &str| answer(200, LIVE_ANSWER.replacen(part, with, 1));
    let cases = [
        ("401", answer(401, r#"{"detail":"bad key"}"#), 401),
        ("402", answer(402, r#"{"detail":"no credits"}"#), 402),
        ("403", answer(403, r#"{"detail":"forbidden"}"#), 403),
        ("429", answer(429, r#"{"detail":"slow down"}"#), 429),
        ("500", answer(500, "oops"), 500),
        ("503", answer(503, r#"{"detail":"down"}"#), 503),
        ("529", answer(529, r#"{"detail":"overloaded"}"#), 529),
        ("connection closed", Does::HangUp, 0),
        ("timeout", Does::Block, 0),
        ("unreadable 200", answer(200, r#"{"answers": "nope"}"#), 0),
        ("200 without answers", answer(200, "{}"), 0),
        ("200 missing an answer", without(r#""positive":{"type":"noul","noul":0.98},"#, ""), 0),
        ("200 with a wrong answer type", without(r#""positive":{"type":"noul","noul":0.98}"#, r#""positive":{"type":"score","score":1}"#), 0),
    ];
    for (name, does_this, status) in cases {
        let clock = FakeClock::new();
        let typesafe = provider(does(Some(does_this), "", clock.clone())).await;
        let subq = provider(answers("subq-snap-1.1")).await;
        let b = brout_with(Some(&typesafe), Some(&subq), &["typesafe/jev-latest", "subq/subq-snap-1.1"], clock).await;

        let r = b.post(&request(None)).await;
        assert_eq!((r.status(), &r.json()["model"]), (200, &json!("subq/subq-snap-1.1")), "{name}");
        let e = b.exchanges().remove(0);
        let [first, second] = e.attempts.as_slice() else { panic!("{name}: {:?}", e.attempts) };
        assert!(first.status == status && !first.error.is_empty(), "{name}: {first:?}");
        assert_eq!(*second, Attempt { model: "subq/subq-snap-1.1".into(), status: 200, ..Attempt::default() }, "{name}");
        let shown = if status == 0 { "no response".into() } else { status.to_string() };
        assert_eq!(b.failovers(), format!("{} typesafe/jev-latest unavailable ({shown}); trying subq/subq-snap-1.1", e.id), "{name}");
    }
}

#[tokio::test]
async fn rejection_does_not_fail_over() {
    for status in [400, 404, 413, 415, 422] {
        let typesafe = provider(move |_| answer(status, r#"{"detail":"caller bug"}"#)).await;
        let subq = provider(answers("subq-snap-1.1")).await;
        let b = brout(Some(&typesafe), Some(&subq), &["typesafe/jev-latest", "subq/subq-snap-1.1"]).await;
        let r = b.post(&request(None)).await;
        assert_eq!((r.status(), r.error().0.as_str()), (status, "rejected"));
        assert_eq!((subq.calls().len(), b.failovers()), (0, String::new()));
    }
}

#[tokio::test]
async fn named_model_does_not_fail_over() {
    let typesafe = provider(|_| answer(529, r#"{"detail":"overloaded"}"#)).await;
    let subq = provider(answers("subq-snap-1.1")).await;
    let b = brout(Some(&typesafe), Some(&subq), &["typesafe/jev-latest", "subq/subq-snap-1.1"]).await;
    let r = b.post(&request(Some(json!("typesafe/jev-latest")))).await;
    assert_eq!((r.status(), r.error().0.as_str()), (529, "unavailable"));
    assert_eq!((subq.calls().len(), b.failovers()), (0, String::new()));
}

#[tokio::test]
async fn auto_skips_models_whose_limits_reject_the_request() {
    let long = "n".repeat(101);
    for body in [
        // SubQ takes 2 to 255 choice options; TypeSafe takes 1.
        r#"{"state": "x", "questions": {"c": {"type": "choice", "criteria": {"only": null}}}}"#.to_string(),
        format!(r#"{{"state": "x", "questions": {{"{long}": {{"type": "noul", "instructions": "?"}}}}}}"#),
    ] {
        let typesafe = provider(answers("jev-1.14.0")).await;
        let subq = provider(answers("subq-snap-1.1")).await;
        let b = brout(Some(&typesafe), Some(&subq), &["subq/subq-snap-1.1", "typesafe/jev-latest"]).await;
        let r = b.post(body.as_bytes()).await;
        assert_eq!((r.status(), &r.json()["model"], subq.calls().len()), (200, &json!("typesafe/jev-1.14.0"), 0));
    }
}

#[tokio::test]
async fn compressed_bodies() {
    let body = request(Some(json!("typesafe/jev-latest")));
    for (encoding, data) in [("gzip", gzip(&body)), ("x-gzip", gzip(&body)), ("zstd", zstd::encode_all(&body[..], 0).unwrap())] {
        let typesafe = provider(answers("jev-1.14.0")).await;
        let b = brout(Some(&typesafe), None, &["typesafe/jev-latest"]).await;
        let r = call(&b.address, "POST", "/v1/systemone", &[("Content-Encoding", encoding)], &data).await;
        assert_eq!(r.status(), 200, "{encoding}: {}", r.text());
        assert!(typesafe.calls()[0].text().contains(r#""state":"The user wrote: I love this product, it works great!""#));
        assert_eq!(b.exchanges()[0].request.as_deref(), Some(&body[..]), "{encoding}");
    }
}

#[tokio::test]
async fn caller_goes_away() {
    let (arrived, mut arrivals) = mpsc::unbounded_channel();
    let typesafe = provider(move |_| {
        let _ = arrived.send(());
        Does::Block
    });
    let typesafe = typesafe.await;
    let b = brout(Some(&typesafe), None, &["typesafe/jev-latest"]).await;

    let body = request(None);
    let mut caller = tokio::net::TcpStream::connect(&b.address).await.unwrap();
    let head = format!("POST /v1/systemone HTTP/1.1\r\nHost: brout\r\nContent-Length: {}\r\n\r\n", body.len());
    caller.write_all(&[head.as_bytes(), &body].concat()).await.unwrap();
    arrivals.recv().await.unwrap();
    drop(caller);

    let e = std::future::poll_fn(|cx| b.finished.lock().unwrap().poll_recv(cx)).await.unwrap();
    assert_eq!((e.status, e.attempts.len(), e.attempts[0].model.as_str()), (STATUS_CANCELED, 1, "typesafe/jev-latest"), "{e:?}");
}

/// A connection that never finished its first request does not hold up a stop for
/// longer than Go lets it: 5 s.
#[tokio::test(start_paused = true)]
async fn a_stop_ends_a_connection_with_half_a_request() {
    let server = Arc::new(Server::new(Options::new(Arc::new(Router::new(Default::default(), vec![], Duration::from_secs(4), Arc::new(RealClock))))));
    // One byte fits, so a write ends once the server has read what is before it.
    let (mut caller, stream) = tokio::io::duplex(1);
    let life = Life::default();
    let opened = tokio::time::Instant::now();
    let stop = async {
        caller.write_all(b"GET /v1/models HTTP/1.1\r\nHo").await.unwrap();
        life.stopping.cancel();
    };
    tokio::join!(server.serve(stream, "127.0.0.1:1".parse().unwrap(), life.clone()), stop);
    assert_eq!(opened.elapsed().as_secs(), 5);
}

#[tokio::test]
async fn models() {
    let (typesafe, subq) = (provider(answers("x")).await, provider(answers("y")).await);
    let b = brout(Some(&typesafe), Some(&subq), &["typesafe/jev-latest", "subq/subq-snap-1.1"]).await;
    let r = call(&b.address, "GET", "/v1/models", &[], b"").await;
    let want = r#"{"models":[{"name":"auto","description":"tries the routing list in order: typesafe/jev-latest, subq/subq-snap-1.1"},{"name":"typesafe/jev-latest","description":"routing 1"},{"name":"subq/subq-snap-1.1","description":"routing 2"}]}"#;
    assert_eq!((r.status(), r.text().trim()), (200, want));
    assert!(is_request_id(r.header("Brout-Request-Id"), SECOND));
}

#[tokio::test]
async fn error_messages_keep_angle_brackets() {
    let typesafe = provider(answers("x")).await;
    let b = brout(Some(&typesafe), None, &["typesafe/jev-latest"]).await;
    let r = b.post(&request(Some(json!("jev-latest")))).await;
    assert!(r.text().contains("<provider>/<model>"), "{}", r.text());
}

#[tokio::test]
async fn unknown_route() {
    let b = brout(None, None, &[]).await;
    let r = call(&b.address, "GET", "/v1/systemone", &[], b"").await;
    let (kind, message) = r.error();
    assert_eq!((r.status(), kind.as_str()), (404, "not_found"));
    assert!(message.contains("GET /v1/systemone"), "{message}");
    assert!(is_request_id(r.header("Brout-Request-Id"), SECOND));
}

/// A program that embeds brout builds a server from a router alone.
#[tokio::test]
async fn router_only_options() {
    let typesafe = provider(answers("x")).await;
    let router = Router::new([system_one("typesafe", systemone::Spec::default(), &typesafe)].into(), vec!["typesafe/jev-latest".into()], gateway::DEFAULT_ATTEMPT_TIMEOUT, Arc::new(RealClock));
    let address = serve(Server::new(Options::new(Arc::new(router)))).await;
    let r = post(&address, &request(None)).await;
    assert_eq!(r.status(), 200, "{}", r.text());
    assert_ne!(r.header("Brout-Request-Id"), "");
}
