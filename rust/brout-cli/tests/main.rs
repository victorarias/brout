//! cmd/brout/main_test.go, converted: it runs the program.

use program::{Home, brout, serve};
use serde_json::json;
use support::{Does, answer, call, post, provider};
use tokio::sync::Semaphore;

mod program;
#[path = "../../brout/tests/support/mod.rs"]
mod support;

const QUESTION: &str = r#"{"state": "x", "questions": {"a": {"type": "noul", "instructions": "?"}}}"#;
const ANSWER: &str = r#"{"model":"jev-1.14.0","answers":{"a":{"type":"noul","noul":0.9}},"usage":{"input_tokens":1,"output_tokens":1}}"#;

#[test]
fn version() {
    let ran = brout(&["version"]);
    assert_eq!((ran.ok, ran.stdout.as_str()), (true, "brout dev\n"));
}

#[test]
fn serve_refuses_a_bad_config() {
    let home = Home::new();
    for (config, want) in [
        (
            "routing = [\"typesafe/jev-latest\"]\n[providers.typesafe]\napi_key_env = \"BROUT_TEST_UNSET_KEY\"\n",
            "providers.typesafe.api_key_env names BROUT_TEST_UNSET_KEY, which is not set in brout's environment (launchd does not pass on your shell's); put the key in the config as api_key",
        ),
        ("routing = [\"openai/gpt-6-luna\"]\n[providers.typesafe]\napi_key = \"k\"\n", r#"routing entry "openai/gpt-6-luna" names provider "openai", which has no [providers.openai] section"#),
        ("routing = [\"jev-latest\"]\n[providers.typesafe]\napi_key = \"k\"\n", r#"routing entry "jev-latest" is not a model id"#),
        ("listen = \"127.0.0.1:0\"\nretries = 3\n", "unknown field retries"),
        ("[providers.typesafe]\nbase_url = \"http://x\"\n", "providers.typesafe needs api_key, api_key_env, headers or headers_env"),
        ("[providers.acme]\napi_key = \"k\"\n", r#"[providers.acme] is not a provider brout knows (typesafe, subq, openai); set protocol = "openai" or "systemone""#),
        ("[providers.acme]\nprotocol = \"grpc\"\napi_key = \"k\"\n", r#"providers.acme.protocol "grpc" is not "openai" or "systemone""#),
        ("[providers.openai]\nprotocol = \"systemone\"\napi_key = \"k\"\n", r#"providers.openai.protocol "systemone" does not match the built-in openai provider, which speaks "openai""#),
        ("[providers.acme]\nprotocol = \"systemone\"\napi_key = \"k\"\n", "providers.acme needs base_url; a custom systemone provider has no default"),
        ("[providers.openai]\napi_key = \"k\"\nheaders = { authorization = \"Bearer other\" }\n", r#"providers.openai.api_key and providers.openai.headers."authorization" both set the Authorization header"#),
        ("[providers.openai]\nheaders = { x-api-key = \"a\", X-API-KEY = \"b\" }\n", r#"providers.openai.headers."X-API-KEY" and providers.openai.headers."x-api-key" both set the X-Api-Key header"#),
        ("[providers.openai]\nheaders = { apikey = \"a\" }\nheaders_env = { ApiKey = \"HOME\" }\n", r#"providers.openai.headers."apikey" and providers.openai.headers_env."ApiKey" both set the Apikey header"#),
        ("[providers.openai]\napi_key = \"k\"\nheaders = { content-type = \"text/plain\" }\n", r#"providers.openai.headers."content-type" sets Content-Type, which brout sets itself"#),
        ("[providers.openai]\nheaders_env = { x-api-key = \"BROUT_TEST_UNSET_KEY\" }\n", r#"providers.openai.headers_env."x-api-key" names BROUT_TEST_UNSET_KEY, which is not set in brout's environment"#),
        ("attempt_timeout = \"soon\"\n", r#"attempt_timeout "soon" is not a positive duration"#),
    ] {
        let path = home.config("config.toml", config);
        let ran = brout(&["serve", "--config", &path]);
        assert!(!ran.ok && ran.stderr.starts_with(&format!("brout: {path}: ")) && ran.stderr.contains(want), "{ran:?}\nwant {want}");
    }
}

#[test]
fn serve_without_config_prints_a_sample() {
    let home = Home::new();
    let path = home.path("missing.toml");
    let ran = brout(&["serve", "--config", path.to_str().unwrap()]);
    assert!(!ran.ok && ran.stderr.contains(&format!("no config at {}", path.display())) && ran.stderr.contains("[providers.typesafe]"), "{ran:?}");
}

#[tokio::test]
async fn serve_answers() {
    let upstream = provider(|call| if call.header("Authorization") == "Bearer from-env" { answer(200, ANSWER) } else { answer(401, "") }).await;
    let home = Home::new();
    let config = format!("listen = \"127.0.0.1:0\"\nrouting = [\"typesafe/jev-latest\"]\n[providers.typesafe]\napi_key_env = \"BROUT_TEST_KEY\"\nbase_url = \"{}\"\n[log]\nenabled = false\n", upstream.url);
    // A proxy is not for calls to this machine.
    let s = serve(&home.config("config.toml", &config), &[("BROUT_TEST_KEY", "from-env"), ("HTTP_PROXY", "http://127.0.0.1:1")]);
    let r = post(&s.address, QUESTION.as_bytes()).await;
    assert_eq!((r.status(), &r.json()["model"]), (200, &json!("typesafe/jev-1.14.0")));
    assert_eq!(s.stop(), "");
}

/// A stop lets the request in flight finish, and takes no new one.
#[tokio::test(flavor = "multi_thread")]
async fn serve_finishes_what_is_in_flight() {
    let (arrived, release) = (std::sync::Arc::new(Semaphore::new(0)), std::sync::Arc::new(std::sync::Barrier::new(2)));
    let (arrive, wait) = (arrived.clone(), release.clone());
    let upstream = provider(move |_| {
        arrive.add_permits(1);
        tokio::task::block_in_place(|| wait.wait());
        answer(200, ANSWER)
    });
    let upstream = upstream.await;
    let home = Home::new();
    let config = format!("listen = \"127.0.0.1:0\"\nrouting = [\"typesafe/jev-latest\"]\n[providers.typesafe]\napi_key = \"k\"\nbase_url = \"{}\"\n[log]\ndir = \"{}\"\n", upstream.url, home.path("logs").display());
    let mut s = serve(&home.config("config.toml", &config), &[]);
    let address = s.address.clone();
    let in_flight = tokio::spawn(async move { post(&address, QUESTION.as_bytes()).await });
    arrived.acquire().await.unwrap().forget();

    s.terminate();
    // The listener closes first, so a refused connection says the stop is under way.
    while tokio::net::TcpStream::connect(&s.address).await.is_ok() {
        tokio::task::yield_now().await;
    }
    tokio::task::block_in_place(|| release.wait());
    assert_eq!(in_flight.await.unwrap().status(), 200);
    assert_eq!(tokio::task::block_in_place(|| s.wait()), "");
}

/// A name that has an IPv4 address is that address, whatever else it has.
#[test]
fn serve_listens_on_ipv4_for_a_name() {
    let home = Home::new();
    let s = serve(&home.config("config.toml", "listen = \"localhost:0\"\n[log]\nenabled = false\n"), &[]);
    assert!(s.address.starts_with("127.0.0.1:"), "{}", s.address);
    s.stop();
}

/// A full disk takes the lines brout prints, not the answers.
#[cfg(target_os = "linux")] // for its /dev/full
#[tokio::test]
async fn serve_answers_with_nowhere_to_print() {
    let upstream = provider(|_| answer(529, r#"{"detail":"overloaded"}"#)).await;
    let home = Home::new();
    let config = format!("listen = \"127.0.0.1:0\"\nrouting = [\"typesafe/jev-latest\"]\n[providers.typesafe]\napi_key = \"k\"\nbase_url = \"{}\"\n[log]\ndir = \"/dev/full/logs\"\n", upstream.url);
    let s = program::serve_with(&home.config("config.toml", &config), &[], std::fs::File::create("/dev/full").unwrap().into());
    let r = post(&s.address, QUESTION.as_bytes()).await;
    assert_eq!((r.status(), r.error().0.as_str()), (503, "unavailable"));
    s.stop();
}

/// A custom provider speaks a built-in protocol, sends only its configured headers,
/// and names itself in model ids and errors.
#[tokio::test]
async fn serve_custom_providers() {
    let upstream = provider(|call| match call.second() {
        "/gw/v1/decisions" => answer(400, r#"{"error":{"message":"bad model"}}"#),
        "/s1/v1/systemone" => answer(200, ANSWER),
        _ => Does::HangUp,
    });
    let upstream = upstream.await;
    let home = Home::new();
    let config = format!(
        r#"
listen = "127.0.0.1:0"
routing = ["s1/jev-latest"]
[providers.gateway]
protocol = "openai"
base_url = "{0}/gw"
headers = {{ x-team = "decisions" }}
headers_env = {{ x-api-key = "BROUT_TEST_GATEWAY_KEY" }}
[providers.s1]
protocol = "systemone"
base_url = "{0}/s1"
api_key = "s1-key"
[log]
enabled = false
"#,
        upstream.url
    );
    let s = serve(&home.config("config.toml", &config), &[("BROUT_TEST_GATEWAY_KEY", "from-env")]);
    let ask = async |model: &str| post(&s.address, QUESTION.replacen('{', &format!("{{\"model\": \"{model}\", "), 1).as_bytes()).await;
    let seen = || upstream.take_calls().iter().map(|c| ["Authorization", "X-Api-Key", "X-Team", "Content-Type"].map(|h| c.header(h).to_string())).collect::<Vec<_>>();

    let r = ask("gateway/gpt-6-luna").await;
    assert_eq!(r.status(), 400);
    assert!(r.text().contains("gateway/gpt-6-luna answered 400: bad model"), "{}", r.text());
    assert_eq!(seen(), [["", "from-env", "decisions", "application/json"]]);
    let r = ask("auto").await;
    assert_eq!((r.status(), &r.json()["model"]), (200, &json!("s1/jev-1.14.0")));
    assert_eq!(seen(), [["Bearer s1-key", "", "", "application/json"]]);
    s.stop();
}

/// A running brout serve takes a hand edit with brout reload, and brout test
/// reports whether a model answers, with no restart.
#[tokio::test(flavor = "multi_thread")]
async fn reload_and_test_talk_to_the_running_serve() {
    let upstream = provider(|call| match call.header("Authorization") {
        "Bearer right" => answer(200, r#"{"model":"jev-1.14.0","answers":{"check":{"type":"choice","choice":"no","confidence":1,"probabilities":{"no":1}}},"usage":{"input_tokens":1,"output_tokens":1}}"#),
        _ => answer(401, r#"{"detail":"invalid API key"}"#),
    });
    let upstream = upstream.await;
    let section = |name: &str, key: &str| format!("[providers.{name}]\nprotocol = \"systemone\"\napi_key = \"{key}\"\nbase_url = \"{}\"\n", upstream.url);
    let providers = format!("{}{}[log]\nenabled = false\n", section("typesafe", "right"), section("wrong", "wrong"));
    let home = Home::new();
    // The commands call the config's listen. A listen on every address is called on
    // loopback, which the management API answers.
    let edit = |listen: &str, routing: &str| home.config("config.toml", &format!("listen = \"{listen}\"\nrouting = [{routing}]\n{providers}"));
    let path = edit("127.0.0.1:0", "\"typesafe/jev-latest\"");
    let s = serve(&path, &[]);
    let url = format!("http://{}", s.address);
    let (_, port) = s.address.split_once(':').unwrap();
    let both = "\"typesafe/jev-latest\", \"wrong/jev-latest\"";

    edit(&format!("0.0.0.0:{port}"), both);
    let ran = brout(&["reload", "--config", &path]);
    assert_eq!((ran.ok, ran.stdout), (true, format!("brout at {url} reloaded its config; routing typesafe/jev-latest, wrong/jev-latest\n")), "{}", ran.stderr);
    let models = call(&s.address, "GET", "/v1/models", &[], b"").await.text();
    assert!(models.contains(r#""name":"wrong/jev-latest""#), "{models}");

    edit(&format!(":{port}"), both);
    let ran = brout(&["test", "typesafe/jev-latest", "--config", &path]);
    assert!(ran.ok && ran.stdout.starts_with("typesafe/jev-latest answered in "), "{ran:?}");
    let ran = brout(&["test", "wrong/jev-latest", "--url", &url, "--config", &path]);
    assert!(!ran.ok && ran.stderr.starts_with("brout: wrong/jev-latest answered 401: ") && ran.stderr.contains("invalid API key"), "{ran:?}");

    edit(&s.address, "\"gatewy/x\"");
    let ran = brout(&["reload", "--config", &path]);
    assert!(!ran.ok && ran.stderr.contains(r#"answered 422: routing entry "gatewy/x" names provider "gatewy""#), "{ran:?}");
    s.stop();
}
