//! server/requestlog_test.go, converted: a server that writes brout's request log.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use brout::gateway::{self, Config, Gateway, Provider, Secret};
use brout::router::Clock;
use brout::server::{Options, Server};
use brout_cli::requestlog;
use serde_json::{Value, json};
use support::{FakeClock, NOON, answer, answers, call, post, provider, serve};

#[path = "../../brout/tests/support/mod.rs"]
mod support;

const REQUEST: &str = r#"{"state": "a < b", "questions": {"happy": {"type": "noul", "instructions": "?"}}}"#;

/// What brout wrote to stderr.
type Lines = Arc<Mutex<Vec<String>>>;

/// brout with the request log in dir, and TypeSafe at url.
async fn brout(url: &str, dir: &Path, clock: Arc<FakeClock>) -> (String, Lines) {
    let gateway = Arc::new(Gateway::new(gateway::Options { clock: Some(clock.clone()), ..Default::default() }));
    let typesafe = Provider { base_url: url.into(), api_key: Secret::set("k"), ..Provider::default() };
    gateway.apply(Config { routing: vec!["typesafe/jev-latest".into()], providers: [("typesafe".to_string(), typesafe)].into(), ..Config::default() }).await.unwrap();
    let lines = Lines::default();
    let warn = lines.clone();
    let log = requestlog::Writer::new(dir.into(), Box::new(move |line| warn.lock().unwrap().push(line.into())));
    let mut options = Options::new(gateway);
    options.now = Arc::new(move || clock.now());
    options.finish = Some(Arc::new(move |exchange| log.finish(exchange)));
    (serve(Server::new(options)).await, lines)
}

/// The lines of one day's log file.
fn log_lines(dir: &Path, day: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(dir.join(format!("{day}.jsonl"))).unwrap();
    assert!(text.ends_with('\n'));
    text.lines().map(|line| serde_json::from_str(line).unwrap_or_else(|err| panic!("{err}: {line}"))).collect()
}

fn no_warnings(line: &str) {
    panic!("a reader warned: {line}");
}

#[tokio::test]
async fn writes_one_line_per_outcome() {
    let live = r#"{"model":"jev-1.14.0","answers":{"happy":{"type":"noul","noul":0.98}},"usage":{"input_tokens":360,"output_tokens":64}}"#;
    let named = REQUEST.replacen('{', "{\"model\": \"typesafe/jev-latest\", ", 1);
    let attempt = |status: u16, error: Option<&str>| match error {
        Some(error) => json!([{"model": "typesafe/jev-latest", "status": status, "error": error, "duration_ms": 0}]),
        None => json!([{"model": "typesafe/jev-latest", "status": status, "duration_ms": 0}]),
    };
    for (does, body, status, requested, model, attempts) in [
        (answer(200, live), &*named, 200, json!("typesafe/jev-latest"), json!("typesafe/jev-1.14.0"), attempt(200, None)),
        (
            answer(400, r#"{"detail":{"error_type":"max_tokens_exceeded"}}"#),
            REQUEST,
            400,
            json!("auto"),
            json!(null),
            attempt(400, Some("typesafe/jev-latest answered 400: max_tokens_exceeded")),
        ),
        (answer(529, r#"{"detail":"overloaded"}"#), REQUEST, 503, json!("auto"), json!(null), attempt(529, Some("typesafe/jev-latest answered 529: overloaded"))),
        (answer(200, live), r#"{"state": "#, 422, json!(null), json!(null), json!([])),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let typesafe = provider(move |_| does.clone()).await;
        let (address, lines) = brout(&typesafe.url, dir.path(), FakeClock::new()).await;
        let r = post(&address, body.as_bytes()).await;
        assert_eq!(r.status(), status, "{}", r.text());

        let logged = log_lines(dir.path(), "2026-10-25");
        let [e] = logged.as_slice() else { panic!("{logged:?}") };
        let want = json!({
            "v": 1,
            "id": r.header("Brout-Request-Id"),
            "time": "2026-10-25T15:30:12Z",
            "duration_ms": 0,
            "requested_model": requested,
            "model": model,
            "status": status,
            "attempts": attempts,
            "replay_of": null,
            // A body that is not JSON is logged as a string.
            "request": serde_json::from_str(body).unwrap_or(json!(body)),
            "response": r.json(),
        });
        assert_eq!(*e, want);
        assert!(lines.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn crosses_utc_midnight() {
    let dir = tempfile::tempdir().unwrap();
    let typesafe = provider(answers("jev-1.14.0")).await;
    let clock = FakeClock::new();
    let (address, _) = brout(&typesafe.url, dir.path(), clock.clone()).await;
    let midnight = UNIX_EPOCH + Duration::from_secs(NOON - NOON % 86400 + 86400);

    clock.set(midnight - Duration::from_millis(100));
    let before = post(&address, REQUEST.as_bytes()).await.header("Brout-Request-Id").to_string();
    clock.set(midnight + Duration::from_millis(100));
    let after = post(&address, REQUEST.as_bytes()).await.header("Brout-Request-Id").to_string();

    for (day, id, time) in [("2026-10-25", &before, "2026-10-25T23:59:59.9Z"), ("2026-10-26", &after, "2026-10-26T00:00:00.1Z")] {
        let logged = log_lines(dir.path(), day);
        assert_eq!((logged.len(), &logged[0]["id"], &logged[0]["time"]), (1, &json!(id), &json!(time)));
        assert_eq!(requestlog::find(dir.path(), id, &no_warnings).unwrap().id, *id);
    }
    let latest = requestlog::latest(dir.path(), 1, &no_warnings).unwrap();
    assert_eq!((latest.len(), &latest[0].id), (1, &after), "the newest across day files");
    assert!(before.starts_with("20261025-235959-") && after.starts_with("20261026-000000-"), "{before} {after}");
}

#[tokio::test]
async fn records_replay_of() {
    let dir = tempfile::tempdir().unwrap();
    let typesafe = provider(answers("jev-1.14.0")).await;
    let (address, _) = brout(&typesafe.url, dir.path(), FakeClock::new()).await;
    call(&address, "POST", "/v1/systemone", &[("Brout-Replay-Of", "20261025-120000-abcdef")], REQUEST.as_bytes()).await;
    assert_eq!(log_lines(dir.path(), "2026-10-25")[0]["replay_of"], "20261025-120000-abcdef");
}

#[tokio::test]
async fn failure_does_not_fail_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    let typesafe = provider(answers("jev-1.14.0")).await;
    let (address, lines) = brout(&typesafe.url, &file, FakeClock::new()).await;
    let r = post(&address, REQUEST.as_bytes()).await;
    assert_eq!(r.status(), 200, "{}", r.text());
    let want = format!("{} request log: mkdir {}: not a directory", r.header("Brout-Request-Id"), file.display());
    assert_eq!(*lines.lock().unwrap(), [want]);
}

/// JSON's limit on nesting holds for the line too, or no reader could read it.
#[tokio::test]
async fn a_body_too_deep_for_the_log_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let typesafe = provider(|_| answer(200, r#"{"answers":{"happy":{"type":"noul","noul":1}}}"#)).await;
    let (address, lines) = brout(&typesafe.url, dir.path(), FakeClock::new()).await;
    let state = "[".repeat(9999) + &"]".repeat(9999);
    let r = post(&address, REQUEST.replacen("\"a < b\"", &state, 1).as_bytes()).await;
    assert_eq!(r.status(), 200, "{}", r.text());
    let want = format!("{} request log: encoding the entry: json: error calling MarshalJSON for type *jsontext.Value: exceeded max depth", r.header("Brout-Request-Id"));
    assert_eq!(*lines.lock().unwrap(), [want]);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn appends_past_a_torn_tail() {
    let dir = tempfile::tempdir().unwrap();
    let day = dir.path().join("2026-10-25.jsonl");
    std::fs::write(&day, r#"{"v":1,"id":"20261025-120000-aaaaaa","request":{"sta"#).unwrap();
    let typesafe = provider(answers("jev-1.14.0")).await;
    let (address, _) = brout(&typesafe.url, dir.path(), FakeClock::new()).await;
    let id = post(&address, REQUEST.as_bytes()).await.header("Brout-Request-Id").to_string();

    let warnings = Mutex::new(Vec::new());
    let warnings = Arc::new(warnings);
    let warn = warnings.clone();
    let found = requestlog::find(dir.path(), &id, &move |line: &str| warn.lock().unwrap().push(line.to_string())).unwrap();
    assert_eq!(found.id, id);
    assert_eq!(*warnings.lock().unwrap(), [format!("{}:1: skipped: not a log entry: unexpected end of JSON input", day.display())]);
}
