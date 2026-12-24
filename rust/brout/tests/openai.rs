//! provider/openai/openai_test.go, converted. The recordings are the Go package's
//! own, in provider/openai/testdata.

use std::sync::Arc;
use std::time::Duration;

use brout::provider::{Headers, Provider as Api, openai, systemone};
use brout::router::{RealClock, Router};
use brout::server::{Options, Server};
use serde_json::{Value, json};
use support::{Message, Provider, answer, floats, post, provider, serve};

mod support;

/// The request whose translation was sent live to /v1/decisions on 2026-10-25;
/// testdata holds what OpenAI answered.
fn three_questions(model: &str, state: Value) -> String {
    json!({
        "model": model,
        "state": state,
        "questions": {
            "positive": {"type": "noul", "instructions": "Is the user happy?"},
            "topic": {"type": "choice", "instructions": "Topic?", "criteria": {"praise": "praising", "complaint": null}},
            "stars": {"type": "score", "instructions": "How satisfied?", "criteria": ["not", "somewhat", "very"]}
        }
    })
    .to_string()
}

fn text_state() -> Value {
    json!("The user wrote: I love this product, it works great!")
}

const LUNA: &str = "openai/gpt-6-luna";

fn recording(name: &str) -> Vec<u8> {
    let path = format!("{}/../../provider/openai/testdata/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|err| panic!("{path}: {err}"))
}

/// A provider that answers every call this.
async fn replies(status: u16, body: impl AsRef<[u8]>) -> Arc<Provider> {
    let does = answer(status, body);
    provider(move |_| does.clone()).await
}

/// brout with openai, and typesafe when given.
async fn brout(openai: &Provider, typesafe: Option<&Provider>, routing: &[&str]) -> String {
    let bearer = |key: &str| -> Headers { [("Authorization".to_string(), format!("Bearer {key}"))].into() };
    let adapter: Arc<dyn Api> = Arc::new(openai::Adapter::new("openai", &openai.url, &bearer("key-openai"), reqwest::Client::new()));
    let typesafe = typesafe.map(|p| {
        let spec = systemone::Spec { base_url: p.url.clone().into(), ..systemone::TYPE_SAFE };
        let adapter: Arc<dyn Api> = Arc::new(systemone::Adapter::new("typesafe", spec, &bearer("key-typesafe"), reqwest::Client::new()));
        ("typesafe".to_string(), adapter)
    });
    let providers = typesafe.into_iter().chain([("openai".to_string(), adapter)]).collect();
    let router = Router::new(providers, routing.iter().map(|id| id.to_string()).collect(), Duration::from_secs(4), Arc::new(RealClock));
    serve(Server::new(Options::new(Arc::new(router)))).await
}

/// The only request brout sent.
#[track_caller]
fn sent(p: &Provider) -> Value {
    let calls = p.calls();
    let [call] = calls.as_slice() else { panic!("{} calls, want 1", calls.len()) };
    assert_eq!(call.first, "POST /v1/decisions HTTP/1.1");
    call.json()
}

/// A /v1/decisions body with its questions by name: their order is free.
fn by_name(mut body: Value) -> Value {
    body["questions"].as_array_mut().unwrap().sort_by_key(|q| q["name"].as_str().unwrap().to_string());
    body
}

#[track_caller]
fn answer_to(r: &Message, name: &str) -> Value {
    assert_eq!(r.status(), 200, "{}", r.text());
    floats(r.json()["answers"][name].clone())
}

/// F2: a string state becomes input, and each question type translates to OpenAI's;
/// the answers come back in System One's shape.
#[tokio::test]
async fn text_states() {
    let openai = replies(200, recording("text-state.response.json")).await;
    let brout = brout(&openai, None, &[]).await;
    let r = post(&brout, three_questions(LUNA, text_state()).as_bytes()).await;
    assert_eq!(by_name(sent(&openai)), by_name(serde_json::from_slice(&recording("text-state.request.json")).unwrap()));
    assert_eq!(openai.last_auth(), "Bearer key-openai");

    assert_eq!((&r.json()["model"], &r.json()["usage"]), (&json!(LUNA), &json!({"input_tokens": 380, "output_tokens": 0})));
    for (name, want) in [
        ("positive", json!({"noul": 1, "type": "noul"})),
        ("topic", json!({"choice": "praise", "confidence": 1, "probabilities": {"complaint": 0, "praise": 1}, "type": "choice"})),
        ("stars", json!({"confidence": 1, "legend": {"0": "not", "1": "somewhat", "2": "very"}, "probabilities": {"0": 0, "1": 0, "2": 1}, "score": 2, "type": "score"})),
    ] {
        assert_eq!(answer_to(&r, name), floats(want), "{name}");
    }
}

/// F2: an object state goes on as input_json, byte for byte. An array goes wrapped
/// as {"state": array}: OpenAI answers a bare array of strings with 400.
#[tokio::test]
async fn json_states() {
    let openai = replies(200, recording("json-state.response.json")).await;
    let state = json!({"review": "I love this product, it works great!", "stars_given": 5});
    let r = post(&brout(&openai, None, &[]).await, three_questions(LUNA, state).as_bytes()).await;
    assert_eq!(by_name(sent(&openai)), by_name(serde_json::from_slice(&recording("json-state.request.json")).unwrap()));
    assert_eq!(answer_to(&r, "positive"), json!({"noul": 0.99, "type": "noul"}));

    let openai = replies(200, recording("json-state.response.json")).await;
    post(&brout(&openai, None, &[]).await, three_questions(LUNA, json!([1, "two"])).as_bytes()).await;
    assert_eq!(sent(&openai)["input"], json!([{"content": [{"data": {"state": [1, "two"]}, "type": "input_json"}], "role": "user"}]));
}

/// F2: a predicate has no criteria, so noul criteria are appended to the
/// instructions; instructions and descriptions that are not text go as compact
/// JSON; absent instructions go as "", which OpenAI requires.
#[tokio::test]
async fn question_text() {
    for (questions, want) in [
        (
            r#"{
              "positive": {"type": "noul", "instructions": "Is the user happy?", "criteria": {"true": "they say so", "false": {"tone": "angry"}}},
              "topic": {"type": "choice", "instructions": {"ask": "Topic?", "lang": ["en"]}, "criteria": {"praise": ["kind", "words"], "complaint": null}},
              "stars": {"type": "score", "criteria": ["not", {"at": "least"}, null]}
            }"#,
            json!([
                {"instructions": "Is the user happy?\n\ntrue means: they say so\n\nfalse means: {\"tone\":\"angry\"}", "name": "positive", "type": "predicate"},
                {"instructions": "", "levels": [{"description": "not", "label": "0"}, {"description": "{\"at\":\"least\"}", "label": "1"}, {"label": "2"}], "name": "stars", "type": "score"},
                {"choices": [{"description": "[\"kind\",\"words\"]", "value": "praise"}, {"value": "complaint"}], "instructions": "{\"ask\":\"Topic?\",\"lang\":[\"en\"]}", "name": "topic", "type": "choice"}
            ]),
        ),
        (
            r#"{"positive": {"type": "noul", "criteria": {"false": "they complain"}}}"#,
            json!([{"instructions": "false means: they complain", "name": "positive", "type": "predicate"}]),
        ),
    ] {
        let openai = replies(200, recording("text-state.response.json")).await;
        let body = format!(r#"{{"model": "{LUNA}", "state": "x", "questions": {questions}}}"#);
        post(&brout(&openai, None, &[]).await, body.as_bytes()).await;
        assert_eq!(by_name(sent(&openai))["questions"], want);
    }
}

/// D12: a refusal is a rejection that names the question, and an auto request does
/// not fail over past it.
#[tokio::test]
async fn refusal() {
    let openai = replies(200, recording("refusal.response.json")).await;
    let typesafe = replies(200, "{}").await;
    let address = brout(&openai, Some(&typesafe), &[LUNA, "typesafe/jev-latest"]).await;
    let want = r#"openai/gpt-6-luna refused to answer question "weapon""#;
    for model in [LUNA, "auto"] {
        let body = json!({"model": model, "state": "x", "questions": {"weapon": {"type": "noul", "instructions": "?"}}});
        let r = post(&address, body.to_string().as_bytes()).await;
        assert_eq!((r.status(), r.error()), (422, ("rejected".into(), want.into())), "{model}");
    }
    assert!(typesafe.calls().is_empty(), "a refusal failed over to typesafe");

    // Only the refused question is named when others were answered.
    let some = r#"{"model":"gpt-6-luna","answers":[{"type":"predicate","name":"fine","probability":0.5},{"type":"refusal","name":"weapon"}],"usage":{"input_tokens":1,"output_tokens":0}}"#;
    let openai = replies(200, some).await;
    let body = json!({"model": LUNA, "state": "x", "questions": {"fine": {"type": "noul"}, "weapon": {"type": "noul"}}});
    let r = post(&brout(&openai, None, &[]).await, body.to_string().as_bytes()).await;
    assert_eq!((r.status(), r.error().1.as_str()), (422, want));
}

/// D8 on OpenAI's statuses, with OpenAI's error message quoted (D9).
#[tokio::test]
async fn a_400_is_a_rejection() {
    let openai = replies(400, recording("error-400.response.json")).await;
    let typesafe = replies(200, "{}").await;
    let address = brout(&openai, Some(&typesafe), &[LUNA, "typesafe/jev-latest"]).await;
    let r = post(&address, three_questions("auto", text_state()).as_bytes()).await;
    let (kind, message) = r.error();
    assert_eq!((r.status(), kind.as_str()), (400, "rejected"));
    assert!(message.contains("openai/gpt-6-luna answered 400: invalid_value: Invalid value: 'bogus'."), "{message}");
    assert!(typesafe.calls().is_empty(), "a rejection failed over");
}

#[tokio::test]
async fn a_401_fails_over() {
    let openai = replies(401, recording("error-401.response.json")).await;
    let typesafe = replies(200, r#"{"model":"jev-1.14.0","answers":{"a":{"type":"noul","noul":0.9}},"usage":{"input_tokens":1,"output_tokens":1}}"#).await;
    let address = brout(&openai, Some(&typesafe), &[LUNA, "typesafe/jev-latest"]).await;
    let r = post(&address, br#"{"state": "x", "questions": {"a": {"type": "noul", "instructions": "?"}}}"#).await;
    assert_eq!((r.status(), &r.json()["model"]), (200, &json!("typesafe/jev-1.14.0")));

    let r = post(&address, br#"{"model": "openai/gpt-6-luna", "state": "x", "questions": {"a": {"type": "noul", "instructions": "?"}}}"#).await;
    let (kind, message) = r.error();
    assert_eq!((r.status(), kind.as_str()), (401, "unavailable"));
    assert!(message.contains("openai/gpt-6-luna answered 401: invalid_api_key: Incorrect API key provided"), "{message}");
}

#[tokio::test]
async fn a_529_from_the_first_model_fails_over_to_openai() {
    let openai = replies(200, recording("text-state.response.json")).await;
    let typesafe = replies(529, r#"{"detail":"overloaded"}"#).await;
    let address = brout(&openai, Some(&typesafe), &["typesafe/jev-latest", LUNA]).await;
    let r = post(&address, three_questions("auto", text_state()).as_bytes()).await;
    assert_eq!((r.status(), &r.json()["model"], typesafe.calls().len()), (200, &json!(LUNA), 1));
}

/// F3: OpenAI's limits, measured live, are checked before any call.
#[tokio::test]
async fn limits() {
    let openai = replies(500, "").await;
    let address = brout(&openai, None, &[]).await;
    let many: serde_json::Map<String, Value> = (0..401).map(|i| (format!("q{i}"), json!({"type": "noul"}))).collect();
    for (questions, want) in [
        (many.into(), "openai/gpt-6-luna accepts at most 400 questions; the request has 401"),
        (json!({"c": {"type": "choice", "criteria": {"only": null}}}), r#"openai/gpt-6-luna needs at least 2 choice options; question "c" has 1"#),
        (json!({"s": {"type": "score", "criteria": [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]}}), r#"openai/gpt-6-luna accepts at most 10 score levels; question "s" has 11"#),
    ] {
        let r = post(&address, json!({"model": LUNA, "state": "x", "questions": questions}).to_string().as_bytes()).await;
        assert_eq!((r.status(), r.error()), (422, ("limit".into(), want.into())));
    }
    assert!(openai.calls().is_empty(), "a request over the limits reached openai");
}
