//! gateway/gateway_test.go, converted.

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use brout::BoxFuture;
use brout::decision::{Request, encode, parse};
use brout::gateway::{self, Config, Error, Gateway, OPENAI, Options, Provider, SYSTEM_ONE, Secret, Store, parse_toml};
use brout::router::Clock;
use serde_json::json;
use support::{Does, answer, provider};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

mod support;

/// Never ends an attempt timeout, so a test decides when a call ends.
struct StillClock;

impl Clock for StillClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH
    }

    fn after(&self, _: Duration) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// A System One provider that answers as model.
async fn fake(model: &'static str) -> Arc<support::Provider> {
    provider(move |_| answers(model)).await
}

fn answers(model: &str) -> Does {
    let checked = json!({"type": "choice", "choice": "yes", "confidence": 1, "probabilities": {"yes": 1}});
    let body = json!({"model": model, "answers": {"a": {"type": "noul", "noul": 0.5}, "check": checked}, "usage": {"input_tokens": 1, "output_tokens": 1}});
    answer(200, body.to_string())
}

/// A custom System One provider at url with key.
fn custom(url: &str, key: &str) -> Provider {
    Provider { protocol: SYSTEM_ONE.into(), base_url: url.into(), api_key: Secret::set(key), ..Provider::default() }
}

fn doc<const N: usize>(routing: &[&str], providers: [(&str, Provider); N]) -> Config {
    Config { routing: routing.iter().map(|id| id.to_string()).collect(), providers: providers.map(|(name, p)| (name.to_string(), p)).into(), ..Config::default() }
}

fn question() -> Request {
    parse(&br#"{"state": "x", "questions": {"a": {"type": "noul", "instructions": "?"}}}"#[..].into()).unwrap()
}

/// The model that answers an auto request.
async fn decide(g: &Gateway) -> String {
    match g.decide(&CancellationToken::new(), &question()).await.0 {
        Ok(response) => response.model,
        Err(err) => panic!("decide: {err}"),
    }
}

fn new(options: Options) -> Gateway {
    Gateway::new(Options { clock: Some(Arc::new(StillClock)), ..options })
}

/// What a secret encodes as: its value, true for a kept one, or null.
fn value(s: &Secret) -> String {
    String::from_utf8(encode(s)).unwrap()
}

#[track_caller]
fn refused(result: Result<(), Error>) -> (String, String) {
    let err = result.expect_err("it was not refused");
    (err.field.clone().unwrap_or_else(|| panic!("no field: {err}")), err.message)
}

/// An apply changes which model the next request calls, with no restart, while a
/// request already in flight finishes on the router it started on.
#[tokio::test(flavor = "multi_thread")]
async fn apply_swaps_the_router_under_load() {
    let (arrived, release) = (Arc::new(Semaphore::new(0)), Arc::new(std::sync::Barrier::new(2)));
    let (arrive, wait) = (arrived.clone(), release.clone());
    let slow = provider(move |_| {
        arrive.add_permits(1);
        tokio::task::block_in_place(|| wait.wait());
        answers("old-1")
    });
    let (slow, fresh) = (slow.await, fake("new-1").await);

    let g = Arc::new(new(Options::default()));
    let empty = g.decide(&CancellationToken::new(), &question()).await.0.unwrap_err();
    assert_eq!(empty.kind, "no_model_fits");
    g.apply(doc(&["old/m"], [("old", custom(&slow.url, "k"))])).await.unwrap();
    let old = g.clone();
    let in_flight = tokio::spawn(async move { decide(&old).await });
    arrived.acquire().await.unwrap().forget();

    g.apply(doc(&["new/m"], [("new", custom(&fresh.url, "k"))])).await.unwrap();
    assert_eq!(decide(&g).await, "new/new-1");
    assert_eq!(g.routing(), ["new/m"]);
    tokio::task::block_in_place(|| release.wait());
    assert_eq!(in_flight.await.unwrap(), "old/old-1");
}

/// config never returns a secret value, in Rust, JSON, TOML or a print.
#[tokio::test]
async fn config_never_returns_a_secret() {
    let f = fake("m").await;
    let g = new(Options::default());
    let headers = [("x-api-key", "secret-header"), ("x-team", "secret-team")].map(|(h, v)| (h.to_string(), Secret::set(v))).into();
    let given = doc(&["gateway/m"], [("gateway", Provider { protocol: OPENAI.into(), headers, ..custom(&f.url, "sk-secret-key") })]);
    g.apply(given.clone()).await.unwrap();

    let got = g.config();
    let p = &got.providers["gateway"];
    assert!(p.api_key.is_kept() && p.headers.values().all(Secret::is_kept), "{p:?}");
    let json = String::from_utf8(encode(&got)).unwrap();
    let want = format!(r#"{{"routing":["gateway/m"],"providers":{{"gateway":{{"protocol":"openai","base_url":"{}","api_key":true,"headers":{{"x-api-key":true,"x-team":true}}}}}}}}"#, f.url);
    assert_eq!(json, want);
    let key = &given.providers["gateway"].api_key;
    for shown in [json, got.toml(), format!("{got:?}"), format!("{given:?} {given:#?}"), format!("{key} {key:?}")] {
        assert!(!shown.contains("secret-") && !shown.contains("sk-"), "a secret shows: {shown}");
    }

    // The document as read applies back, an empty header included.
    let mut with_empty = g.config();
    with_empty.providers.get_mut("gateway").unwrap().headers.insert("x-empty".into(), Secret::set(""));
    g.apply(with_empty).await.unwrap();
    let read = g.config();
    assert!(read.providers["gateway"].headers["x-empty"].is_none());
    g.apply(read).await.unwrap();
}

/// A kept secret stays with the base_url and protocol it was given for.
#[tokio::test]
async fn apply_keeps_a_secret_only_for_its_server() {
    let (f, other) = (fake("m").await, fake("m").await);
    let g = new(Options::default());
    let headers = [("x-team".to_string(), Secret::set("team-1"))].into();
    g.apply(doc(&["gw/m"], [("gw", Provider { headers, ..custom(&f.url, "key-1") })])).await.unwrap();

    // The document as read, applied back with a second routing entry.
    let mut read = g.config();
    read.routing.push("gw/n".into());
    g.apply(read).await.unwrap();
    decide(&g).await;
    assert_eq!(f.last_auth(), "Bearer key-1");

    let kept = g.config().providers["gw"].clone();
    let moved = Provider { base_url: other.url.clone(), ..kept.clone() };
    let mut new_header = kept.clone();
    new_header.headers.insert("x-new".into(), Secret::KEPT);
    for (changed, field, want) in [
        (moved.clone(), "providers.gw.api_key", "but providers.gw.base_url changed; give the secret again"),
        (Provider { protocol: OPENAI.into(), ..kept }, "providers.gw.api_key", "but providers.gw.protocol changed"),
        (Provider { api_key: Secret::set("key-2"), ..moved }, "providers.gw.headers.\"x-team\"", "base_url changed"),
        (new_header, "providers.gw.headers.\"x-new\"", "none is stored"),
    ] {
        let (got, message) = refused(g.apply(doc(&["gw/m"], [("gw", changed)])).await);
        assert!(got == field && message.contains(want), "{got}: {message}\nwant {field}: {want}");
    }

    // A new value for every secret moves the provider.
    g.apply(doc(&["gw/m"], [("gw", custom(&other.url, "key-2"))])).await.unwrap();
    decide(&g).await;
    assert_eq!(other.last_auth(), "Bearer key-2");
}

/// A refused apply or reload leaves the old document serving.
#[tokio::test]
async fn refused_changes_keep_the_old_document() {
    let f = fake("m").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let write = |text: &str| std::fs::write(&path, text).unwrap();
    write(&format!("routing = [\"good/m\"]\n[providers.good]\nprotocol = \"systemone\"\nbase_url = \"{}\"\napi_key = \"k\"\n", f.url));
    let g = new(Options { store: Some(gateway::file(&path)), ..Options::default() });
    g.reload().await.unwrap();
    let before = encode(&g.config());

    let mut bad = g.config();
    bad.routing.push("gatewy/gpt-6-luna".into());
    let want = r#"routing entry "gatewy/gpt-6-luna" names provider "gatewy", which has no [providers.gatewy] section"#;
    assert_eq!(refused(g.apply(bad).await), ("routing[1]".into(), want.into()));
    write("routing = [\"good/m\"]\n[providers.good]\nprotocol = \"grpc\"\napi_key = \"k\"\n");
    assert_eq!(refused(g.reload().await).0, "providers.good.protocol");
    write("routing = [");
    g.reload().await.expect_err("reload of a broken file passed");

    assert_eq!(decide(&g).await, "good/m");
    assert_eq!(encode(&g.config()), before);
}

/// Refuses every save.
struct FailingStore(Config);

impl Store for FailingStore {
    fn load(&self) -> BoxFuture<'_, Result<Config, Error>> {
        Box::pin(async { Ok(self.0.clone()) })
    }

    fn save(&self, _: Config) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async { Err("disk full".to_string().into()) })
    }
}

/// A failed save refuses the apply and leaves the old document serving.
#[tokio::test]
async fn failed_save_keeps_the_old_document() {
    let (a, b) = (fake("a-1").await, fake("b-1").await);
    let store = FailingStore(doc(&["a/m"], [("a", custom(&a.url, "k"))]));
    let g = new(Options { store: Some(Arc::new(store)), ..Options::default() });
    g.reload().await.unwrap();
    let err = g.apply(doc(&["b/m"], [("b", custom(&b.url, "k"))])).await.unwrap_err();
    assert_eq!(err, Error { field: None, message: "disk full".into() });
    assert_eq!((decide(&g).await, g.routing()), ("a/a-1".into(), vec!["a/m".to_string()]));
}

/// A host with no env refuses a document that names environment variables.
#[tokio::test]
async fn environment_names_need_env() {
    let f = fake("m").await;
    let team = Provider { headers_env: [("x-team".to_string(), "GW_TEAM".to_string())].into(), ..custom(&f.url, "") };
    let key = Provider { api_key_env: "GW_KEY".into(), ..custom(&f.url, "") };
    let both = Provider { api_key_env: "GW_KEY".into(), ..team.clone() };
    let (field, message) = refused(new(Options::default()).apply(doc(&["gw/m"], [("gw", both)])).await);
    assert_eq!(field, "providers.gw.api_key_env");
    assert!(message.contains("providers.gw.api_key_env names GW_KEY; launchd does not inherit your shell environment"), "{message}");
    let (field, message) = refused(new(Options::default()).apply(doc(&["gw/m"], [("gw", team)])).await);
    assert_eq!(field, "providers.gw.headers_env.\"x-team\"");
    assert!(message.contains("put the value in the config under headers"), "{message}");

    let env = |name: &str| (name == "GW_KEY").then(|| "from-env".to_string());
    let g = new(Options { env: Some(Arc::new(env)), ..Options::default() });
    g.apply(doc(&["gw/m"], [("gw", key)])).await.unwrap();
    decide(&g).await;
    assert_eq!(f.last_auth(), "Bearer from-env");
}

/// The file store keeps the host fields, writes mode 600, and serves a hand edit
/// after reload.
#[tokio::test]
async fn file_store() {
    let (a, b) = (fake("a-1").await, fake("b-1").await);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = format!(
        r#"# my comment
listen = "127.0.0.1:7990"
routing = ["a/m"]

[providers.a]
protocol = "systemone"
base_url = "{}"
api_key = "key-a"

[log]
enabled = false
dir = "~/brout-logs"
"#,
        a.url
    );
    std::fs::write(&path, original).unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o644)).unwrap();
    let g = new(Options { store: Some(gateway::file(&path)), ..Options::default() });
    g.reload().await.unwrap();

    let mut read = g.config();
    read.routing = vec!["b/m".into(), "a/m".into()];
    read.attempt_timeout = gateway::Duration(3_000_000_000);
    let headers = [("x-api-key".to_string(), Secret::set("key b"))].into();
    read.providers.insert("b".into(), Provider { headers, ..custom(&b.url, "") });
    g.apply(read).await.unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let (saved, host) = parse_toml(text.as_bytes()).unwrap();
    assert_eq!(host, ["listen", "log"]);
    for kept in [r#"listen = "127.0.0.1:7990""#, "enabled = false", r#"dir = "~/brout-logs""#] {
        assert!(text.contains(kept), "{kept} is lost:\n{text}");
    }
    assert_eq!((value(&saved.providers["a"].api_key), value(&saved.providers["b"].headers["x-api-key"])), ("\"key-a\"".into(), "\"key b\"".into()));
    assert_eq!((saved.routing, saved.attempt_timeout), (vec!["b/m".to_string(), "a/m".to_string()], gateway::Duration(3_000_000_000)));
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "save left files");
    // Saving the same document again writes the same bytes.
    g.apply(g.config()).await.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

    // A hand edit, then reload.
    let edited = text.replace(r#"routing = ["b/m", "a/m"]"#, r#"routing = ["a/m"]"#);
    assert_ne!(edited, text);
    std::fs::write(&path, &edited).unwrap();
    assert_eq!(decide(&g).await, "b/b-1");
    g.reload().await.unwrap();
    assert_eq!(decide(&g).await, "a/a-1");

    // A file must hold its secrets: true in place of one is refused.
    std::fs::write(&path, edited.replace(r#"api_key = "key-a""#, "api_key = true")).unwrap();
    let (field, message) = refused(g.reload().await);
    assert_eq!(field, "providers.a.api_key");
    assert!(message.contains("a config file must hold the secret itself"), "{message}");
}

/// save through a symbolic link writes the file it points to and keeps the link.
#[tokio::test]
async fn file_store_keeps_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let (target, link) = (dir.path().join("dotfiles.toml"), dir.path().join("config.toml"));
    std::fs::write(&target, "listen = \"127.0.0.1:7990\"\n").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let g = new(Options { store: Some(gateway::file(&link)), ..Options::default() });
    g.apply(doc(&["typesafe/jev-latest"], [("typesafe", Provider { api_key: Secret::set("k"), ..Provider::default() })])).await.unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    let text = std::fs::read_to_string(&target).unwrap();
    assert!(text.contains("typesafe/jev-latest") && text.contains(r#"listen = "127.0.0.1:7990""#), "{text}");
}

/// parse_toml reads true as kept, names the host fields, and refuses unknown
/// fields.
#[test]
fn parses_toml() {
    let (doc, host) = parse_toml(b"listen = \"x\"\nrouting = [\"gw/m\"]\n[providers.gw]\napi_key = true\nheaders = { x-team = true, x-id = \"v\" }\n").unwrap();
    let p = &doc.providers["gw"];
    assert_eq!(host, ["listen"]);
    assert!(p.api_key.is_kept() && p.headers["x-team"].is_kept());
    assert_eq!(value(&p.headers["x-id"]), "\"v\"");
    assert_eq!(parse_toml(doc.toml().as_bytes()).unwrap().0.toml(), doc.toml());
    let err = parse_toml(b"retries = 3\n").unwrap_err();
    assert_eq!(err, Error::field("retries", "unknown field retries"));
    parse_toml(b"[providers.gw]\napi_key = false\n").expect_err("api_key = false parsed");
}

/// test sends one question to the named model and returns the attempt.
#[tokio::test]
async fn test_returns_the_attempt() {
    let good = fake("m").await;
    let refuses = provider(|_| answer(401, r#"{"detail":{"error_type":"invalid_api_key","message":"bad key"}}"#)).await;
    let g = new(Options::default());
    g.apply(doc(&[], [("good", custom(&good.url, "k")), ("bad", custom(&refuses.url, "k"))])).await.unwrap();
    let ctx = CancellationToken::new();
    let a = g.test(&ctx, "good/m").await;
    assert_eq!((a.model.as_str(), a.status, a.error.as_str()), ("good/m", 200, ""));
    let a = g.test(&ctx, "bad/m").await;
    assert!(a.status == 401 && a.error.contains("bad/m answered 401: invalid_api_key: bad key"), "{a:?}");
    let a = g.test(&ctx, "none/m").await;
    assert!(a.status == 0 && a.error.contains("not configured"), "{a:?}");
    let a = g.test(&ctx, "").await;
    assert!(a.status == 0 && !a.error.is_empty(), "{a:?}");
}
