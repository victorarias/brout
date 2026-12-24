//! Holds the port against what the Go code answered. go run ./internal/rustcases
//! write makes the files these tests read.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine;
use serde_json::Value;

use brout::decision::encode;
use brout::gateway::{self, Gateway, parse_toml};
use brout::golang::json::{Encode, Writer, marshal};
use brout::golang::proxy::NoProxy;
use brout::golang::{canonical_header, duration_string, parse_duration, quote};
use brout::provider::client;
use brout::server::{Options, Server};
use support::{Does, call, provider, serve};

mod support;

fn cases(name: &str) -> Value {
    serde_json::from_str(&read(name)).unwrap()
}

fn read(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../testdata").join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// Bytes as the Go code writes them: a string, or base64 when not UTF-8.
fn bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::Null => Vec::new(),
        Value::String(s) => s.as_bytes().to_vec(),
        v => base64::engine::general_purpose::STANDARD.decode(v["base64"].as_str().unwrap()).unwrap(),
    }
}

fn strings(v: &Value) -> BTreeMap<String, String> {
    v.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()
}

fn replace(data: &[u8], from: &str, to: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        if data[at..].starts_with(from.as_bytes()) {
            out.extend(to.bytes());
            at += from.len();
        } else {
            out.push(data[at]);
            at += 1;
        }
    }
    out
}

/// Cuts the reason a call failed on the way, which the port says in its own
/// words.
fn without_reason(body: &[u8]) -> String {
    let body = String::from_utf8(body.to_vec()).unwrap();
    let mut parts = body.split("Post \\\"");
    let mut out = parts.next().unwrap().to_string();
    for part in parts {
        let (url, reason) = part.split_once("\\\": ").unwrap();
        let end = reason.find("; ").or(reason.find("\"}}")).unwrap();
        out.push_str(&format!("Post {url}{}", &reason[end..]));
    }
    out
}

/// Zeroes the one part of an answer that differs from run to run.
fn without_duration(body: Vec<u8>) -> Vec<u8> {
    let Ok(text) = String::from_utf8(body.clone()) else { return body };
    match text.split_once("\"duration_ms\":") {
        Some((before, after)) => format!("{before}\"duration_ms\":0{}", after.trim_start_matches(|c: char| c.is_ascii_digit())).into(),
        None => body,
    }
}

#[tokio::test]
async fn exchanges_answer_as_go_does() {
    // What the provider does with the calls of a case. The last one stays.
    let next = Arc::new(Mutex::new(Vec::new()));
    let does = next.clone();
    let upstream = provider(move |_| {
        let mut does = does.lock().unwrap();
        if does.len() > 1 { does.remove(0) } else { does[0].clone() }
    });
    let upstream = upstream.await;
    let other = upstream.url.replace("127.0.0.1", "localhost");
    let config = read("config.toml").replace("http://upstream", &upstream.url);
    let client = client().unwrap();
    let mut wrong = Vec::new();
    for case in cases("exchanges.json").as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let does = |answer: &Value| match answer["status"].as_u64().unwrap() as u16 {
            0 => Does::HangUp,
            status => match answer["headers"]["Location"].as_str() {
                Some(location) => Does::Moved(status, location.replace("http://upstream", &upstream.url).replace("http://other", &other), bytes(&answer["body"])),
                None => Does::Answer(status, bytes(&answer["body"])),
            },
        };
        *next.lock().unwrap() = [Some(&case["upstream"]), case.get("then")].into_iter().flatten().map(does).collect();

        let gateway = Arc::new(Gateway::new(gateway::Options { client: Some(client.clone()), ..Default::default() }));
        gateway.apply(parse_toml(config.as_bytes()).unwrap().0).await.unwrap();
        let mut options = Options::new(gateway.clone());
        options.manage = Some(gateway.clone());
        let address = serve(Server::new(options)).await;
        let (method, target) = (case["method"].as_str().unwrap(), case["target"].as_str().unwrap());
        let body = replace(&bytes(&case["body"]), "http://upstream", &upstream.url);
        let headers: Vec<(&str, &str)> = case["headers"].as_array().into_iter().flatten().map(|h| (h[0].as_str().unwrap(), h[1].as_str().unwrap())).collect();
        let got = call(&address, method, target, &headers, &body).await;

        let want = &case["want"];
        let seen = ["Content-Type", "Location"].into_iter().filter_map(|h| Some((h.to_string(), got.headers.get(h)?.clone())));
        let id = got.headers.get("Brout-Request-Id").map(|_| ("Brout-Request-Id".to_string(), "set".to_string()));
        let got_headers: BTreeMap<_, _> = seen.chain(id).collect();
        let mut got_body = without_duration(replace(&got.body, &upstream.url, "http://upstream"));
        let mut want_body = bytes(&want["body"]);
        if case["upstream"]["status"] == 0 || case["upstream"]["headers"]["Location"] == "http://[bad/" {
            (got_body, want_body) = (without_reason(&got_body).into(), without_reason(&want_body).into());
        }
                let mut check = |what: &str, got: String, want: String| {
            if got != want {
                wrong.push(format!("{name}: {what}\n   got {got}\n  want {want}"));
            }
        };
        let show = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        check("status", got.second().into(), want["status"].to_string());
        check("headers", format!("{got_headers:?}"), format!("{:?}", strings(&want["headers"])));
        check("body", show(&got_body), show(&want_body));
        let sent = upstream.take_calls();
        let sent = sent.iter().map(|m| {
            let headers: Vec<_> = m.headers.iter().filter(|(k, _)| ["Authorization", "Content-Type", "X-Api-Key", "X-Team"].contains(&k.as_str())).collect();
            format!("{} {headers:?} {}", m.second(), String::from_utf8_lossy(&m.body))
        });
        let want_sent = case["sent"].as_array().into_iter().flatten().map(|s| {
            format!("{} {:?} {}", s["path"].as_str().unwrap(), strings(&s["headers"]).iter().collect::<Vec<_>>(), String::from_utf8_lossy(&bytes(&s["body"])))
        });
        check("sent", sent.collect::<Vec<_>>().join("\n"), want_sent.collect::<Vec<_>>().join("\n"));
        if case.get("after").is_some() {
            check("document after", show(&replace(&marshal(&gateway.config()), &upstream.url, "http://upstream")), show(&bytes(&case["after"])));
        }
    }
    assert!(wrong.is_empty(), "{} differences\n{}", wrong.len(), wrong.join("\n"));
}

#[tokio::test]
async fn documents_read_and_save_as_go_does() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut wrong = Vec::new();
    for case in cases("documents.json").as_array().unwrap() {
        let input = bytes(&case["text"]);
        let mut check = |what: &str, got: String| {
            let want = case[what].as_str().unwrap_or_default();
            if got != want {
                wrong.push(format!("{:?}: {what}\n   got {got}\n  want {want}", String::from_utf8_lossy(&input)));
            }
        };
        let (doc, host) = match parse_toml(&input) {
            Ok(parsed) => parsed,
            Err(err) => {
                check("field", err.field.unwrap_or_default());
                // The words of the TOML library are not the port's to copy.
                if case.get("from_toml").is_none() {
                    check("error", err.message);
                }
                continue;
            }
        };
        check("error", String::new());
        check("json", String::from_utf8(marshal(&doc)).unwrap());
        check("toml", doc.toml());
        assert_eq!(host, case["host"].as_array().into_iter().flatten().map(|h| h.as_str().unwrap()).collect::<Vec<_>>());

        std::fs::write(&path, &input).unwrap();
        let env = |name: &str| match name {
            "SET" => Some("from-env".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let gateway = Gateway::new(gateway::Options { store: Some(gateway::file(&path)), env: Some(Arc::new(env)), ..Default::default() });
        if let Err(err) = gateway.reload().await {
            check("load_field", err.field.unwrap_or_default());
            check("load_error", err.message);
            continue;
        }
        check("load_error", String::new());
        gateway.apply(gateway.config()).await.unwrap();
        check("saved", std::fs::read_to_string(&path).unwrap());
    }
    assert!(wrong.is_empty(), "{} differences\n{}", wrong.len(), wrong.join("\n"));
}

struct Float(f64);

impl Encode for Float {
    fn encode(&self, w: &mut Writer) {
        w.float(self.0);
    }
}

#[test]
fn values_print_as_go_prints_them() {
    let values = cases("values.json");
    let pairs = |name: &str| -> Vec<(String, String)> { serde_json::from_value(values[name].clone()).unwrap() };
    for (s, want) in pairs("quote") {
        assert_eq!(quote(&s), want);
    }
    for (name, want) in pairs("headers") {
        assert_eq!(canonical_header(&name), want);
    }
    for (bits, want) in pairs("floats") {
        let f = f64::from_bits(u64::from_str_radix(&bits, 16).unwrap());
        assert_eq!(String::from_utf8(encode(&Float(f))).unwrap(), want);
    }
    let no_proxy = NoProxy::parse(values["no_proxy"].as_str().unwrap());
    for (url, want) in pairs("direct") {
        assert_eq!(no_proxy.matches(&url.parse().unwrap()).to_string(), want, "{url}");
    }
    for case in values["durations"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        match parse_duration(text) {
            Ok(nanos) => assert_eq!((Some(nanos), Some(duration_string(nanos).as_str())), (case["nanos"].as_i64(), case["string"].as_str()), "{text}"),
            Err(err) => assert_eq!(Some(err.as_str()), case["error"].as_str(), "{text}"),
        }
    }
}
