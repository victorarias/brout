//! cmd/brout/logs_test.go, converted: it runs the program.

use std::sync::Arc;

use program::{Home, Serve, brout, exists, serve};
use serde_json::{Value, json};
use support::{Provider, answer, post, provider};

mod program;
#[path = "../../brout/tests/support/mod.rs"]
mod support;

const HAPPY: &str = r#"{"model": "typesafe/jev-latest", "state": "I love it", "questions": {
  "happy": {"type": "noul", "instructions": "Happy?"},
  "topic": {"type": "choice", "instructions": "Topic?", "criteria": {"praise": null, "complaint": null}}}}"#;

/// A System One provider that answers every request as the model it was asked for.
async fn echo_model() -> Arc<Provider> {
    let echo = |call: &support::Message| {
        let model = format!("{}-resolved", call.json()["model"].as_str().unwrap());
        // No confidence: replay still shows the choice.
        let answers = json!({"happy": {"type": "noul", "noul": 0.75}, "topic": {"type": "choice", "choice": "praise"}});
        answer(200, json!({"model": model, "answers": answers, "usage": {"input_tokens": 1, "output_tokens": 1}}).to_string())
    };
    provider(echo).await
}

/// A config that listens on listen, with TypeSafe at upstream and a [log] table.
fn config(listen: &str, upstream: &Provider, log: &str) -> String {
    format!("listen = \"{listen}\"\nrouting = [\"typesafe/jev-latest\"]\n[providers.typesafe]\napi_key = \"k\"\nbase_url = \"{}\"\n[log]\n{log}\n", upstream.url)
}

/// Asks a running brout and returns the request's id.
async fn ask(s: &Serve) -> String {
    let id = post(&s.address, HAPPY.as_bytes()).await.header("Brout-Request-Id").to_string();
    assert_ne!(id, "");
    id
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_show_and_replay() {
    let upstream = echo_model().await;
    let home = Home::new();
    let dir = home.path("logs");
    let path = home.config("config.toml", &config("127.0.0.1:0", &upstream, &format!("dir = \"{}\"", dir.display())));
    let s = serve(&path, &[]);
    let id = ask(&s).await;

    let ran = brout(&["logs", "--config", &path]);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    let [_, line] = lines.as_slice() else { panic!("{ran:?}") };
    assert!(line.starts_with(&format!("{id}  ")) && line.contains("  typesafe/jev-latest-resolved  200  ") && line.ends_with("  happy, topic"), "{line}");

    let ran = brout(&["logs", "show", &id, "--config", &path]);
    assert!(ran.stdout.starts_with(&format!("{{\n  \"v\": 1,\n  \"id\": \"{id}\",")) && ran.stdout.contains(r#""state": "I love it""#), "{ran:?}");

    let ran = brout(&["replay", &id, "--model", "typesafe/jev-next", "--config", &path, "--url", &format!("http://{}", s.address)]);
    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let text = std::fs::read_to_string(file).unwrap();
    let newest: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    let replay_id = newest["id"].as_str().unwrap();
    let want = format!(
        "replayed {id} as {replay_id}\n\n\
         QUESTION  BEFORE: typesafe/jev-latest-resolved  AFTER: typesafe/jev-next-resolved\n\
         happy     noul 0.750                            noul 0.750\n\
         topic     choice praise                         choice praise\n"
    );
    assert_eq!((ran.ok, ran.stdout, ran.stderr.as_str()), (true, want, ""));
    assert_eq!((&newest["replay_of"], &newest["requested_model"]), (&json!(id), &json!("typesafe/jev-next")));

    let ran = brout(&["logs", "--config", &path, "--limit", "1"]);
    assert!(ran.stdout.contains(replay_id) && ran.stdout.trim().ends_with(&format!("happy, topic (replay of {id})")) && !ran.stdout.contains(&format!("{id}  ")), "{ran:?}");
    s.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_finds_the_server_from_the_config() {
    let upstream = echo_model().await;
    let home = Home::new();
    let log = format!("dir = \"{}\"", home.path("logs").display());
    let s = serve(&home.config("serve.toml", &config("127.0.0.1:0", &upstream, &log)), &[]);
    let id = ask(&s).await;
    // The client's config names the address serve bound.
    let client = home.config("client.toml", &config(&s.address, &upstream, &log));
    let ran = brout(&["replay", &id, "--config", &client]);
    assert!(ran.ok && ran.stdout.starts_with(&format!("replayed {id} as ")), "{ran:?}");
    s.stop();
}

#[test]
fn readers_skip_bad_lines() {
    let home = Home::new();
    let dir = home.path("logs");
    std::fs::create_dir(&dir).unwrap();
    let path = home.config("config.toml", &format!("[log]\ndir = \"{}\"\n", dir.display()));
    let good = |id: &str, request: &str| {
        format!(r#"{{"v":1,"id":"{id}","time":"2026-10-25T15:30:12Z","duration_ms":1,"requested_model":"auto","model":null,"status":422,"attempts":[],"replay_of":null,"request":{request},"response":{{"detail":{{"error_type":"invalid_request","message":"m"}}}}}}"#)
    };
    let day = dir.join("2026-10-25.jsonl");
    let lines = [
        &good("20261025-153012-aaaaaa", r#"{"questions":{"a":{}}}"#),
        r#"{"v":2,"id":"20261025-153013-bbbbbb","future":true}"#,
        &good("20261025-153014-cccccc", "null"),
        r#"{"v":1,"id":"20261025-153015-dddddd","request":{"sta"#,
    ];
    std::fs::write(&day, lines.join("\n")).unwrap();

    let ran = brout(&["logs", "--config", &path]);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    let [_, first, second] = lines.as_slice() else { panic!("{ran:?}") };
    assert!(first.starts_with("20261025-153014-cccccc") && second.starts_with("20261025-153012-aaaaaa"), "{ran:?}");
    let day = day.display();
    assert_eq!(ran.stderr, format!("{day}:2: skipped: entry version 2; this brout reads version 1\n{day}:4: skipped: not a log entry: unexpected end of JSON input\n"));

    let ran = brout(&["logs", "show", "20261025-153014-cccccc", "--config", &path]);
    assert!(ran.ok && ran.stdout.contains(r#""id": "20261025-153014-cccccc""#), "{ran:?}");
    // show stops at the entry, so the torn line after it goes unread.
    let ran = brout(&["logs", "show", "20261025-153012-aaaaaa", "--config", &path]);
    assert_eq!((ran.ok, ran.stderr.as_str()), (true, ""));
    let ran = brout(&["replay", "20261025-153014-cccccc", "--config", &path]);
    assert_eq!((ran.ok, ran.stderr.lines().last()), (false, Some("brout: request 20261025-153014-cccccc has no logged body to replay")));
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_without_a_server() {
    let upstream = echo_model().await;
    let home = Home::new();
    let path = home.config("config.toml", &config("127.0.0.1:0", &upstream, &format!("dir = \"{}\"", home.path("logs").display())));
    let s = serve(&path, &[]);
    let id = ask(&s).await;
    let ran = brout(&["replay", &id, "--config", &path, "--url", "http://127.0.0.1:1"]);
    assert!(!ran.ok && ran.stderr.contains("running brout serve at http://127.0.0.1:1, which did not answer"), "{ran:?}");
    s.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_log_writes_nothing() {
    let upstream = echo_model().await;
    let home = Home::new();
    let dir = home.path("logs");
    let s = serve(&home.config("config.toml", &config("127.0.0.1:0", &upstream, &format!("enabled = false\ndir = \"{}\"", dir.display()))), &[]);
    ask(&s).await;
    s.stop();
    assert!(!exists(&dir));
}

#[test]
fn logs_without_the_key_in_the_environment() {
    let home = Home::new();
    let dir = home.path("logs");
    let dir = dir.display();
    let path = home.config("config.toml", &format!("[providers.typesafe]\napi_key_env = \"BROUT_TEST_UNSET_KEY\"\n[log]\ndir = \"{dir}\"\n"));
    let ran = brout(&["logs", "--config", &path]);
    assert_eq!((ran.ok, ran.stdout), (true, format!("no requests logged in {dir}\n")));
    let ran = brout(&["logs", "show", "20261025-153012-7f3a9c", "--config", &path]);
    assert_eq!((ran.ok, ran.stderr), (false, format!("brout: no request 20261025-153012-7f3a9c: {dir}/2026-10-25.jsonl does not exist\n")));
    #[cfg(target_os = "linux")] // for its /dev/full
    {
        let mut logs = program::command(&["logs", "show", "20261025-153012-7f3a9c", "--config", &path]);
        std::fs::create_dir(home.path("logs")).unwrap();
        std::fs::write(home.path("logs/2026-10-25.jsonl"), "{\"v\":1,\"id\":\"20261025-153012-7f3a9c\"}\n").unwrap();
        let ran: program::Ran = logs.stdout(std::fs::File::create("/dev/full").unwrap()).output().unwrap().into();
        assert_eq!((ran.ok, ran.stderr.as_str()), (false, "brout: write /dev/stdout: no space left on device\n"));
    }
    let ran = brout(&["logs", "show", "../etc", "--config", &path]);
    assert!(!ran.ok && ran.stderr.contains(r#""../etc" is not a brout request id"#), "{ran:?}");
}
