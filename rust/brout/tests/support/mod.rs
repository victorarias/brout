//! The world around brout, for the tests: a provider on a real socket, a caller
//! that speaks HTTP by hand, and a clock that moves when told.

#![allow(dead_code)] // each test program uses a part of it

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use brout::BoxFuture;
use brout::golang::canonical_header;
use brout::router::Clock;
use brout::server::{Life, Server};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// One HTTP message: its first line, its headers and its body.
#[derive(Clone, Debug, Default)]
pub struct Message {
    pub first: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl Message {
    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }

    /// The path of a request, or the status of a response.
    pub fn second(&self) -> &str {
        self.first.split(' ').nth(1).unwrap_or_default()
    }

    pub fn status(&self) -> u16 {
        self.second().parse().unwrap_or(0)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into()
    }

    #[track_caller]
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("body is not JSON: {} {}", self.first, self.text()))
    }

    /// Checks brout's error shape and returns its type and message.
    #[track_caller]
    pub fn error(&self) -> (String, String) {
        let body = self.json();
        let detail = body["detail"].as_object().filter(|d| body.as_object().unwrap().len() == 1 && d.len() == 2);
        let detail = detail.unwrap_or_else(|| panic!("not brout's error shape: {}", self.text()));
        (detail["error_type"].as_str().unwrap().into(), detail["message"].as_str().unwrap().into())
    }
}

/// Reads one message. A body with no length ends with the connection.
pub async fn read_message(stream: &mut TcpStream, no_body: bool) -> Message {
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
    let no_body = no_body || length.is_none() && !first.starts_with("HTTP/"); // a request says its length
    while !no_body && length.is_none_or(|l| body.len() < l) {
        if stream.read_buf(&mut body).await.unwrap_or(0) == 0 {
            break;
        }
    }
    Message { first, headers, body }
}

/// Sends one request to address and reads its answer. A header given here
/// replaces the usual one, and "-" leaves it out.
pub async fn call(address: &str, method: &str, target: &str, headers: &[(&str, &str)], body: &[u8]) -> Message {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut head = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    if !headers.iter().any(|(k, _)| *k == "Host") {
        head.push_str(&format!("Host: {address}\r\n"));
    }
    for (k, v) in headers.iter().filter(|(_, v)| *v != "-") {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    // brout can answer and close before it read a body it refuses.
    let _ = stream.write_all(&[head.as_bytes(), b"\r\n", body].concat()).await;
    read_message(&mut stream, method == "HEAD").await
}

/// Asks for a decision.
pub async fn post(address: &str, body: &[u8]) -> Message {
    call(address, "POST", "/v1/systemone", &[("Content-Type", "application/json")], body).await
}

/// Serves on a port of its own until the test ends.
pub async fn serve(server: Server) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = Arc::new(server);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(server.clone().serve(stream, address, Life::default()));
        }
    });
    address.to_string()
}

/// What a provider does with a call.
#[derive(Clone)]
pub enum Does {
    Answer(u16, Vec<u8>),
    /// Answers with a Location.
    Moved(u16, String, Vec<u8>),
    /// Sends the status and a part of the body, and then as Block.
    Stall(u16, Vec<u8>),
    /// Closes the connection without an answer.
    HangUp,
    /// Never answers, and ends when brout closes the connection.
    Block,
}

pub fn answer(status: u16, body: impl AsRef<[u8]>) -> Does {
    Does::Answer(status, body.as_ref().into())
}

/// A provider that keeps what it was sent.
pub struct Provider {
    pub url: String,
    calls: Mutex<Vec<Message>>,
}

impl Provider {
    pub fn calls(&self) -> Vec<Message> {
        self.calls.lock().unwrap().clone()
    }

    pub fn take_calls(&self) -> Vec<Message> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    pub fn last_auth(&self) -> String {
        self.calls().last().map(|call| call.header("Authorization").into()).unwrap_or_default()
    }
}

/// Starts a provider that does what handler says with each call.
pub async fn provider(handler: impl Fn(&Message) -> Does + Send + Sync + 'static) -> Arc<Provider> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = Arc::new(Provider { url: format!("http://{}", listener.local_addr().unwrap()), calls: Mutex::default() });
    let (serving, handler) = (provider.clone(), Arc::new(handler));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (serving, handler) = (serving.clone(), handler.clone());
            tokio::spawn(async move {
                let message = read_message(&mut stream, false).await;
                serving.calls.lock().unwrap().push(message.clone());
                match handler(&message) {
                    Does::HangUp => {}
                    Does::Block => {
                        let _ = stream.read_to_end(&mut Vec::new()).await;
                    }
                    Does::Stall(status, body) => {
                        let head = format!("HTTP/1.1 {status} Status\r\nContent-Length: {}\r\n\r\n", body.len() + 1);
                        let _ = stream.write_all(&[head.as_bytes(), &body].concat()).await;
                        let _ = stream.read_to_end(&mut Vec::new()).await;
                    }
                    Does::Answer(status, body) => write_answer(&mut stream, status, "", &body).await,
                    Does::Moved(status, location, body) => write_answer(&mut stream, status, &format!("Location: {location}\r\n"), &body).await,
                }
            });
        }
    });
    provider
}

async fn write_answer(stream: &mut TcpStream, status: u16, headers: &str, body: &[u8]) {
    let length = if matches!(status, 204 | 304) { String::new() } else { format!("Content-Length: {}\r\n", body.len()) };
    let head = format!("HTTP/1.1 {status} Status\r\nConnection: close\r\n{headers}{length}\r\n");
    let _ = stream.write_all(&[head.as_bytes(), body].concat()).await;
}

/// Answers every question it is asked, as model, with the first choice and the
/// lowest level.
pub fn answers(model: &str) -> impl Fn(&Message) -> Does + Send + Sync + use<> {
    let model = model.to_string();
    move |call| {
        let request = call.json();
        let answers: serde_json::Map<String, Value> = request["questions"].as_object().unwrap().iter().map(|(name, q)| {
            let answer = match q["type"].as_str().unwrap() {
                "noul" => json!({"type": "noul", "noul": 0.5}),
                "choice" => {
                    let first = q["criteria"].as_object().unwrap().keys().next().unwrap();
                    json!({"type": "choice", "choice": first, "confidence": 1, "probabilities": {first: 1}})
                }
                _ => json!({"type": "score", "score": 0, "confidence": 1, "legend": {}, "probabilities": {"0": 1}}),
            };
            (name.clone(), answer)
        }).collect();
        answer(200, json!({"model": model, "answers": answers, "usage": {"input_tokens": 1, "output_tokens": 1}}).to_string())
    }
}

/// A clock that stands still at 2026-10-25 15:30:12 UTC, or where set moves it.
/// Its timers end only when a test fires them.
pub struct FakeClock {
    at: Mutex<SystemTime>,
    timers: Mutex<CancellationToken>,
}

/// 2026-10-25 15:30:12 UTC.
pub const NOON: u64 = 1_792_942_212;

impl FakeClock {
    pub fn new() -> Arc<FakeClock> {
        Arc::new(FakeClock { at: Mutex::new(UNIX_EPOCH + Duration::from_secs(NOON)), timers: Mutex::default() })
    }

    pub fn set(&self, at: SystemTime) {
        *self.at.lock().unwrap() = at;
    }

    /// Ends every timer that runs.
    pub fn fire(&self) {
        std::mem::take(&mut *self.timers.lock().unwrap()).cancel();
    }
}

impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        *self.at.lock().unwrap()
    }

    fn after(&self, _: Duration) -> BoxFuture<'static, ()> {
        Box::pin(self.timers.lock().unwrap().clone().cancelled_owned())
    }
}

/// The value with every number as a float, so that 1 equals 1.0.
pub fn floats(value: Value) -> Value {
    match value {
        Value::Number(n) => json!(n.as_f64()),
        Value::Array(values) => values.into_iter().map(floats).collect(),
        Value::Object(members) => members.into_iter().map(|(name, value)| (name, floats(value))).collect(),
        value => value,
    }
}

/// Whether id is a request id of the such as 20261025-153012.
pub fn is_request_id(id: &str, second: &str) -> bool {
    id.strip_prefix(second).and_then(|rest| rest.strip_prefix('-')).is_some_and(|hex| hex.len() == 6 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}
