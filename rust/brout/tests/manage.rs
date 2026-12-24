//! server/manage_test.go, converted.

use std::sync::{Arc, Mutex};

use brout::gateway::{self, Config, Gateway, Provider, SYSTEM_ONE, Secret};
use brout::server::{Options, Server};
use http_body_util::{BodyExt, Full};
use serde_json::{Value, json};
use support::{Message, answer, answers, call, provider, serve};
use tokio_util::sync::CancellationToken;

mod support;

/// brout as brout serve runs it: one gateway behind both the decision API and the
/// management API.
struct Managed {
    address: String,
    /// How many requests reached the request log.
    logged: Arc<Mutex<usize>>,
}

async fn managed(gateway: Gateway) -> Managed {
    let gateway = Arc::new(gateway);
    let logged = Arc::new(Mutex::new(0));
    let mut options = Options::new(gateway.clone());
    options.manage = Some(gateway);
    let count = logged.clone();
    options.finish = Some(Arc::new(move |_| {
        *count.lock().unwrap() += 1;
        Box::pin(async {})
    }));
    Managed { address: serve(Server::new(options)).await, logged }
}

impl Managed {
    /// Sends a request with body, which may be "", as brout reload and brout test
    /// do: with Content-Type: application/json unless it is a GET.
    async fn call(&self, method: &str, path: &str, body: &str) -> Message {
        let headers: &[_] = if method == "GET" { &[] } else { &[("Content-Type", "application/json")] };
        call(&self.address, method, path, headers, body.as_bytes()).await
    }

    async fn put(&self, doc: Value) -> Message {
        self.call("PUT", "/v1/config", &doc.to_string()).await
    }

    async fn decide(&self, model: &str) -> Message {
        let body = json!({"model": model, "state": "x", "questions": {"happy": {"type": "noul", "instructions": "?"}}});
        self.call("POST", "/v1/systemone", &body.to_string()).await
    }
}

/// The type, field and message of a management error.
#[track_caller]
fn config_error(r: &Message) -> (String, String, String) {
    let body = r.json();
    let text = |name: &str| body["detail"][name].as_str().unwrap_or_default().to_string();
    assert_eq!(body.as_object().map(|b| b.len()), Some(1), "not brout's error shape: {}", r.text());
    (text("error_type"), text("field"), text("message"))
}

fn system_one(url: &str, api_key: Value) -> Value {
    json!({"protocol": "systemone", "base_url": url, "api_key": api_key})
}

#[tokio::test]
async fn read_shows_true_for_every_secret() {
    let m = managed(Gateway::new(Default::default())).await;
    let doc = |key: Value, header: Value, team: Value| {
        json!({
            "routing": ["typesafe/jev-latest", "gateway/gpt-6-luna"],
            "attempt_timeout": "4s",
            "providers": {
                "typesafe": {"api_key": key},
                "gateway": {"protocol": "openai", "base_url": "https://gateway.example.com/openai", "headers": {"x-api-key": header, "x-team": team}}
            }
        })
    };
    let put = m.put(doc(json!("sk-typesafe-value"), json!("gw-key-value"), json!("team-value"))).await;
    let get = m.call("GET", "/v1/config", "").await;
    for r in [put, get] {
        assert_eq!((r.status(), r.json()), (200, doc(json!(true), json!(true), json!(true))));
        assert!(!r.text().contains("-value"), "an answer holds a secret value: {}", r.text());
    }
}

#[tokio::test]
async fn put_applies_to_the_next_request() {
    let (one, two) = (provider(answers("jev-one")).await, provider(answers("jev-two")).await);
    let m = managed(Gateway::new(Default::default())).await;
    let r = m.put(json!({"routing": ["one/jev-latest"], "providers": {"one": system_one(&one.url, json!("key-one"))}})).await;
    assert_eq!(r.status(), 200, "{}", r.text());
    assert_eq!(m.decide("auto").await.json()["model"], "one/jev-one");

    // Routing moves to a new provider; one keeps its stored key.
    let providers = json!({"one": system_one(&one.url, json!(true)), "two": system_one(&two.url, json!("key-two"))});
    let r = m.put(json!({"routing": ["two/jev-latest", "one/jev-latest"], "providers": providers})).await;
    assert_eq!(r.status(), 200, "{}", r.text());
    assert_eq!(m.decide("auto").await.json()["model"], "two/jev-two");
    assert_eq!(m.decide("one/jev-latest").await.status(), 200);
    assert_eq!((two.last_auth(), one.last_auth()), ("Bearer key-two".into(), "Bearer key-one".into()));
    assert_eq!(*m.logged.lock().unwrap(), 3, "the 3 decisions and no management request");
}

#[tokio::test]
async fn refused_put_keeps_the_document() {
    let (stored, other) = (provider(answers("jev-stored")).await, provider(answers("jev-other")).await);
    let m = managed(Gateway::new(Default::default())).await;
    let r = m.put(json!({"routing": ["one/jev-latest"], "providers": {"one": system_one(&stored.url, json!("key-one"))}})).await;
    assert_eq!(r.status(), 200, "{}", r.text());
    let before = m.call("GET", "/v1/config", "").await.text();

    for (routing, url, field, message) in [
        ("gatewy/gpt-6-luna", &stored.url, "routing[0]", r#"routing entry "gatewy/gpt-6-luna" names provider "gatewy", which has no [providers.gatewy] section"#),
        ("one/jev-latest", &other.url, "providers.one.api_key", "providers.one.base_url changed; give the secret again"),
    ] {
        let r = m.put(json!({"routing": [routing], "providers": {"one": system_one(url, json!(true))}})).await;
        let (kind, got, text) = config_error(&r);
        assert_eq!((r.status(), kind.as_str(), got.as_str()), (422, "invalid_config", field));
        assert!(text.contains(message), "{text}");
        assert_eq!(m.call("GET", "/v1/config", "").await.text(), before);
        assert_eq!(m.decide("auto").await.json()["model"], "one/jev-stored");
    }
    assert!(other.calls().is_empty(), "a kept key must never reach another server");

    for (body, message) in [
        (r#"{"listen": "0.0.0.0:7979"}"#, r#"unknown field "listen""#),
        ("null", "one JSON object"),
        ("[]", "one JSON object"),
        (r#"{} {"providers": {"typesafe": {"api_key": "k"}}}"#, "after the document"),
        (r#"{"routing": []} x"#, "after the document"),
    ] {
        let r = m.call("PUT", "/v1/config", body).await;
        let (kind, _, text) = config_error(&r);
        assert_eq!((r.status(), kind.as_str()), (422, "invalid_request"), "{body}");
        assert!(text.contains(message), "{body}: {text}");
        assert_eq!(m.call("GET", "/v1/config", "").await.text(), before, "{body}");
    }
}

#[tokio::test]
async fn test_returns_the_attempt() {
    let good = provider(answers("jev-good")).await;
    let bad = provider(|_| answer(401, r#"{"detail":"invalid API key"}"#)).await;
    let gateway = Gateway::new(Default::default());
    let custom = |url: &str| Provider { protocol: SYSTEM_ONE.into(), base_url: url.into(), api_key: Secret::set("k"), ..Provider::default() };
    let providers = [("good".to_string(), custom(&good.url)), ("bad".to_string(), custom(&bad.url))].into();
    gateway.apply(Config { providers, ..Config::default() }).await.unwrap();
    let m = managed(gateway).await;

    let r = m.call("POST", "/v1/config/test", r#"{"model": "good/jev-latest"}"#).await;
    let body = r.json();
    assert_eq!((r.status(), &body["model"], &body["status"]), (200, &json!("good/jev-latest"), &json!(200)));
    assert!(body.get("error").is_none() && body["duration_ms"].is_u64(), "{body}");
    let r = m.call("POST", "/v1/config/test", r#"{"model": "bad/jev-latest"}"#).await;
    let body = r.json();
    assert_eq!((r.status(), &body["model"], &body["status"]), (200, &json!("bad/jev-latest"), &json!(401)));
    assert!(body["error"].as_str().unwrap().contains("invalid API key"), "{body}");
    assert_eq!((good.calls().len(), bad.calls().len(), *m.logged.lock().unwrap()), (1, 1, 0));
}

#[tokio::test]
async fn reload_reads_the_store() {
    let typesafe = provider(answers("x")).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let section = format!("[providers.typesafe]\napi_key = \"k\"\nbase_url = \"{}\"\n", typesafe.url);
    let write = |head: &str, section: &str| std::fs::write(&path, format!("{head}\n{section}")).unwrap();
    write(r#"routing = ["typesafe/jev-latest"]"#, &section);
    let gateway = Gateway::new(gateway::Options { store: Some(gateway::file(&path)), ..Default::default() });
    gateway.reload().await.unwrap();
    let m = managed(gateway).await;

    write(r#"routing = ["typesafe/jev-latest", "typesafe/jev-2"]"#, &section);
    let r = m.call("POST", "/v1/config/reload", "").await;
    assert_eq!(r.status(), 200, "{}", r.text());
    let reloaded = m.call("GET", "/v1/models", "").await.text();
    assert!(reloaded.contains("\"typesafe/jev-2\""), "{reloaded}");

    for (head, section, field) in [(r#"routing = ["gatewy/x"]"#, &*section, "routing[0]"), ("routing = [", "", ""), ("retries = 3", &section, "retries")] {
        write(head, section);
        let r = m.call("POST", "/v1/config/reload", "").await;
        let (kind, got, _) = config_error(&r);
        assert_eq!((r.status(), kind.as_str(), got.as_str()), (422, "invalid_config", field), "{head}");
        assert_eq!(m.call("GET", "/v1/models", "").await.text(), reloaded, "{head}");
    }
}

#[tokio::test]
async fn refuses_what_a_web_page_or_another_machine_sends() {
    let typesafe = provider(answers("x")).await;
    let gateway = Arc::new(Gateway::new(Default::default()));
    let one = Provider { base_url: typesafe.url.clone(), api_key: Secret::set("k"), ..Provider::default() };
    gateway.apply(Config { providers: [("typesafe".to_string(), one)].into(), ..Config::default() }).await.unwrap();
    let mut options = Options::new(gateway.clone());
    options.manage = Some(gateway.clone());
    let server = Server::new(options);
    let routes = [
        ("GET", "/v1/config", ""),
        ("PUT", "/v1/config", r#"{"providers": {"openai": {"api_key": "k"}}}"#),
        ("POST", "/v1/config/test", r#"{"model": "typesafe/jev-latest"}"#),
        ("POST", "/v1/config/reload", ""),
    ];
    // Hands the server a request as serve does for one that arrived on local.
    let send = async |(method, path, body): (&str, &str, &'static str), local: &str, host: &str, content_type: &str| {
        let mut request = http::Request::builder().method(method).uri(path).header("Host", host);
        if !content_type.is_empty() {
            request = request.header("Content-Type", content_type);
        }
        let request = request.body(Full::from(body)).unwrap();
        let response = server.handle(request, Some(local.parse().unwrap()), &CancellationToken::new()).await;
        let status = response.status().as_u16();
        let body: Value = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let text = |name: &str| body["detail"][name].as_str().unwrap_or_default().to_string();
        (status, text("error_type"), text("message"))
    };
    let unchanged = || assert!(!gateway.config().providers.contains_key("openai"), "a refused PUT applied its document");

    for route in routes {
        for (name, local, host, want) in [
            ("a foreign Host", "127.0.0.1:7979", "rebound.example:7979", r#"names "rebound.example:7979""#),
            ("a Host that only starts like loopback", "127.0.0.1:7979", "127.0.0.1.rebound.example", "Host is a loopback address or localhost"),
            ("no Host", "127.0.0.1:7979", "", "Host is a loopback address or localhost"),
            ("a non-loopback address", "192.168.1.20:7979", "127.0.0.1:7979", "arrived on 192.168.1.20:7979"),
        ] {
            let (status, kind, message) = send(route, local, host, "application/json").await;
            assert!(status == 403 && kind == "forbidden" && message.contains(want), "{route:?} with {name}: {status} {kind}: {message}");
        }
    }
    unchanged();
    // An empty form posted by a page is the reload a page could send.
    for route in &routes[1..] {
        for content_type in ["", "text/plain", "application/x-www-form-urlencoded"] {
            let (status, kind, message) = send(*route, "127.0.0.1:7979", "127.0.0.1:7979", content_type).await;
            assert!(status == 403 && kind == "forbidden" && message.contains("Content-Type: application/json"), "{route:?} with {content_type}: {status} {kind}: {message}");
        }
    }
    unchanged();
    assert!(typesafe.calls().is_empty(), "a refused test called the provider");

    // The same requests from a program on this machine are answered, so the checks
    // above are what refused them.
    for route in routes {
        for (local, host) in [
            ("127.0.0.1:7979", "127.0.0.1:7979"),
            ("127.0.0.1:7979", "localhost:7979"),
            ("127.0.0.1:7979", "LOCALHOST"),
            ("127.0.0.1:7979", "[::1]:7979"),
            ("[::1]:7979", "[::1]:7979"),
            ("[::ffff:127.0.0.1]:7979", "127.0.0.1:7979"), // IPv4 on a listener for both
        ] {
            let (status, kind, message) = send(route, local, host, "application/json; charset=utf-8").await;
            assert_eq!(status, 200, "{route:?} on {local} with Host {host}: {kind}: {message}");
        }
    }
}

#[tokio::test]
async fn not_served_without_manage() {
    let address = serve(Server::new(Options::new(Arc::new(Gateway::new(Default::default()))))).await;
    for (method, path) in [("GET", "/v1/config"), ("PUT", "/v1/config"), ("POST", "/v1/config/test"), ("POST", "/v1/config/reload")] {
        let r = call(&address, method, path, &[("Content-Type", "application/json")], br#"{"model": "typesafe/jev-latest"}"#).await;
        let (kind, message) = r.error();
        assert_eq!((r.status(), kind.as_str()), (404, "not_found"));
        assert!(message.contains(&format!("{method} {path}")), "{message}");
    }
}
