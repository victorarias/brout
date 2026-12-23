//! Holds the port against what the Go code answered. go run ./internal/rustcases
//! write makes the files these tests read.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use brout::decision::encode;
use brout::gateway::{self, Gateway, parse_toml};
use brout::golang::json::{Encode, Writer, marshal};
use brout::golang::{canonical_header, duration_string, parse_duration, quote};
use brout::server::{Life, Options, Server};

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

/// One HTTP message: its first line, its headers and its body.
#[derive(Default)]
struct Message {
    first: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

/// Reads one message. A body with no length ends with the connection.
async fn read_message(stream: &mut TcpStream, no_body: bool) -> Message {
    let mut data = Vec::new();
    let end = loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if stream.read_buf(&mut data).await.unwrap_or(0) == 0 {
            return Message { first: String::from_utf8_lossy(&data).into(), ..Message::default() };
        }
    };
    let head = String::from_utf8(data[..end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap().to_string();
    let headers: BTreeMap<_, _> = lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (canonical_header(k), v.to_string())).collect();
    let mut body = data.split_off(end + 4);
    let length = headers.get("Content-Length").map(|l| l.parse::<usize>().unwrap());
    while !no_body && length.is_none_or(|l| body.len() < l) {
        if stream.read_buf(&mut body).await.unwrap_or(0) == 0 {
            break;
        }
    }
    Message { first, headers, body }
}

/// A provider that answers what it is told and keeps what it was sent.
struct Upstream {
    url: String,
    answer: Mutex<(u16, Vec<u8>)>,
    sent: Mutex<Vec<Message>>,
}

async fn upstream() -> Arc<Upstream> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Arc::new(Upstream { url, answer: Default::default(), sent: Default::default() });
    let serving = upstream.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let message = read_message(&mut stream, false).await;
            serving.sent.lock().unwrap().push(message);
            let (status, body) = serving.answer.lock().unwrap().clone();
            if status == 0 {
                continue;
            }
            let length = if matches!(status, 204 | 304) { String::new() } else { format!("Content-Length: {}\r\n", body.len()) };
            let head = format!("HTTP/1.1 {status} Status\r\nConnection: close\r\n{length}\r\n");
            let _ = stream.write_all(&[head.as_bytes(), &body].concat()).await;
        }
    });
    upstream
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
    let upstream = upstream().await;
    let config = read("config.toml").replace("http://upstream", &upstream.url);
    let client = reqwest::Client::new();
    let mut wrong = Vec::new();
    for case in cases("exchanges.json").as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        *upstream.answer.lock().unwrap() = (case["upstream"]["status"].as_u64().unwrap() as u16, bytes(&case["upstream"]["body"]));

        let gateway = Arc::new(Gateway::new(gateway::Options { client: Some(client.clone()), ..Default::default() }));
        gateway.apply(parse_toml(config.as_bytes()).unwrap().0).await.unwrap();
        let mut options = Options::new(gateway.clone());
        options.manage = Some(gateway.clone());
        let server = Arc::new(Server::new(options));

        let (method, target) = (case["method"].as_str().unwrap(), case["target"].as_str().unwrap());
        let body = replace(&bytes(&case["body"]), "http://upstream", &upstream.url);
        let mut head = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
        let headers: Vec<(&str, &str)> = case["headers"].as_array().into_iter().flatten().map(|h| (h[0].as_str().unwrap(), h[1].as_str().unwrap())).collect();
        if !headers.iter().any(|(k, _)| *k == "Host") {
            head.push_str("Host: 127.0.0.1\r\n");
        }
        for (k, v) in headers.iter().filter(|(_, v)| *v != "-") {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut stream = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (served, _) = listener.accept().await.unwrap();
        let local = served.local_addr().unwrap();
        let serving = tokio::spawn(server.serve(served, local, Life::default()));
        stream.write_all(&[head.as_bytes(), b"\r\n", &body].concat()).await.unwrap();
        let got = read_message(&mut stream, method == "HEAD").await;
        serving.await.unwrap();

        let want = &case["want"];
        let seen = ["Content-Type", "Location"].into_iter().filter_map(|h| Some((h.to_string(), got.headers.get(h)?.clone())));
        let id = got.headers.get("Brout-Request-Id").map(|_| ("Brout-Request-Id".to_string(), "set".to_string()));
        let got_headers: BTreeMap<_, _> = seen.chain(id).collect();
        let mut got_body = without_duration(replace(&got.body, &upstream.url, "http://upstream"));
        let mut want_body = bytes(&want["body"]);
        if case["upstream"]["status"] == 0 {
            (got_body, want_body) = (without_reason(&got_body).into(), without_reason(&want_body).into());
        }
        let status = got.first.split(' ').nth(1).unwrap_or_default().to_string();
        let mut check = |what: &str, got: String, want: String| {
            if got != want {
                wrong.push(format!("{name}: {what}\n   got {got}\n  want {want}"));
            }
        };
        let show = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        check("status", status, want["status"].to_string());
        check("headers", format!("{got_headers:?}"), format!("{:?}", strings(&want["headers"])));
        check("body", show(&got_body), show(&want_body));
        let sent = std::mem::take(&mut *upstream.sent.lock().unwrap());
        let sent = sent.iter().map(|m| {
            let headers: Vec<_> = m.headers.iter().filter(|(k, _)| ["Authorization", "Content-Type", "X-Api-Key", "X-Team"].contains(&k.as_str())).collect();
            format!("{} {headers:?} {}", m.first.split(' ').nth(1).unwrap(), String::from_utf8_lossy(&m.body))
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
    for case in values["durations"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        match parse_duration(text) {
            Ok(nanos) => assert_eq!((Some(nanos), Some(duration_string(nanos).as_str())), (case["nanos"].as_i64(), case["string"].as_str()), "{text}"),
            Err(err) => assert_eq!(Some(err.as_str()), case["error"].as_str(), "{text}"),
        }
    }
}
