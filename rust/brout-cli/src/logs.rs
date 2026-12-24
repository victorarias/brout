//! brout logs, which reads the request log, and brout replay, which sends one of
//! its requests again.

use std::collections::BTreeMap;

use brout::golang::json::{self, Encode, Path, Value, Writer, marshal};
use brout_cli::requestlog::{self, Entry};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue};
use tokio_util::sync::CancellationToken;

use crate::flags::Flags;
use crate::manage::{listen_url, post};
use crate::{complain, config, print, write_out};

fn warn(line: &str) {
    complain(&format!("{line}\n"));
}

/// Lists the newest entries of the request log.
pub fn logs(args: &[String]) -> Result<(), String> {
    let mut flags = Flags::new("logs").int("limit", 20, "how many entries to list, newest first");
    if !flags.parse(args)?.is_empty() {
        return Err("logs takes no arguments; to see one entry, run brout logs show <id>".into());
    }
    let config = config::load_client(&flags.config())?;
    let limit = flags.get("limit").parse().unwrap_or(0); // a limit under 0 lists none
    let entries = requestlog::latest(&config.log.dir, limit, &warn)?;
    if entries.is_empty() {
        print(&format!("no requests logged in {}\n", config.log.dir.display()));
        return Ok(());
    }
    let header = ["ID", "TIME (UTC)", "MODEL", "STATUS", "DURATION", "QUESTIONS"].map(String::from);
    let rows = entries.into_iter().map(|e| {
        let mut questions = question_names(&e.request).join(", ");
        if let Some(id) = &e.replay_of {
            questions.push_str(&format!(" (replay of {id})"));
        }
        [e.id, e.time, e.model.unwrap_or("-".into()), e.status.to_string(), format!("{}ms", e.duration_ms), questions]
    });
    write_out(&table([header].into_iter().chain(rows).collect()))
}

/// Lays rows out in columns, two spaces apart.
fn table<const N: usize>(rows: Vec<[String; N]>) -> String {
    let width = |s: &String| s.chars().count();
    let widths: [usize; N] = std::array::from_fn(|i| rows.iter().map(|row| width(&row[i])).max().unwrap_or(0) + 2);
    let mut out = String::new();
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            out.push_str(cell);
            if i + 1 < N {
                out.push_str(&" ".repeat(widths[i] - width(cell)));
            }
        }
        out.push('\n');
    }
    out
}

/// Prints one entry as indented JSON.
pub fn show(args: &[String]) -> Result<(), String> {
    let mut flags = Flags::new("logs show");
    let ids = flags.parse_all(args)?;
    let [id] = ids.as_slice() else { return Err("usage: brout logs show <id>".into()) };
    let config = config::load_client(&flags.config())?;
    let entry = requestlog::find(&config.log.dir, id, &warn)?;
    write_out(&format!("{}\n", json::indented(json::unmarshal(&entry.raw)?)))
}

/// Sends a logged request through the running server, which routes and logs it like
/// any other request (D10), and compares the answers.
pub async fn replay(ctx: &CancellationToken, args: &[String]) -> Result<(), String> {
    let mut flags = Flags::new("replay")
        .text("model", String::new(), "replay with this model id instead of the logged request's model")
        .text("url", String::new(), "the running brout (default: the config's listen)");
    let ids = flags.parse_all(args)?;
    let [id] = ids.as_slice() else { return Err("usage: brout replay <id> [--model <model id>]".into()) };
    let config = config::load_client(&flags.config())?;
    let url = match flags.get("url") {
        "" => listen_url(&config.listen),
        url => url.to_string(),
    };
    let entry = requestlog::find(&config.log.dir, id, &warn)?;
    let body = replay_body(&entry, flags.get("model"))?;

    let mut headers = HeaderMap::new();
    headers.insert("Brout-Replay-Of", HeaderValue::from_str(&entry.id).map_err(|err| err.to_string())?);
    let answer = post(ctx, &format!("{url}/v1/systemone"), body, headers).await;
    let answer = answer.map_err(|err| format!("brout replay sends the request through the running brout serve at {url}, which did not answer: {err}"))?;

    let new_id = answer.headers.get("Brout-Request-Id").map(|id| String::from_utf8_lossy(id.as_bytes())).unwrap_or_default();
    let (before, after) = (Outcome::of(entry.status, &entry.response), Outcome::of(answer.status.into(), &answer.body));
    let mut rows = vec![["QUESTION".into(), format!("BEFORE: {}", before.title()), format!("AFTER: {}", after.title())]];
    rows.extend(question_names(&entry.request).into_iter().map(|name| {
        let (before, after) = (before.cell(&name), after.cell(&name));
        [name, before, after]
    }));
    print(&format!("replayed {} as {new_id}\n\n{}", entry.id, table(rows)));
    for (when, outcome) in [("before", before), ("after", after)] {
        if let Some((_, message)) = outcome.detail {
            print(&format!("\n{when}: {message}\n"));
        }
    }
    if answer.status != 200 {
        return Err(format!("the replay answered {}", answer.status));
    }
    Ok(())
}

/// The logged request, with its model replaced when model is not empty.
fn replay_body(entry: &Entry, model: &str) -> Result<Vec<u8>, String> {
    let id = &entry.id;
    if entry.request == "null" {
        // brout could not read the body, so there is nothing to send.
        return Err(format!("request {id} has no logged body to replay"));
    }
    let request = json::unmarshal(&entry.request);
    if let Some(text) = request.as_ref().ok().and_then(|value| value.string()) {
        // brout logs a body that is not JSON as a string.
        return if model.is_empty() { Ok(text.into()) } else { Err(format!("request {id} is not JSON, so --model cannot replace its model")) };
    }
    if model.is_empty() {
        return Ok(entry.request.to_vec());
    }
    let mut top = BTreeMap::new();
    let read = request.and_then(|value| {
        json::members(value, &Path::Root(""), "map", |key, value, _| {
            top.insert(key, value.message(&entry.request));
            Ok(())
        })
    });
    read.map_err(|_| format!("request {id} is not a JSON object, so --model cannot replace its model"))?;
    Ok(marshal(&WithModel(top, model)))
}

struct WithModel<'a>(BTreeMap<String, Bytes>, &'a str);

impl Encode for WithModel<'_> {
    fn encode(&self, w: &mut Writer) {
        let mut top: BTreeMap<&str, Option<&Bytes>> = self.0.iter().map(|(key, value)| (key.as_str(), Some(value))).collect();
        top.insert("model", None);
        w.object(|w| {
            for (key, value) in top {
                match value {
                    Some(value) => w.key(key).raw(value),
                    None => w.key(key).string(self.1),
                }
            }
        });
    }
}

/// The question names of a logged request, sorted.
fn question_names(request: &[u8]) -> Vec<String> {
    let mut names: BTreeMap<String, ()> = BTreeMap::new();
    each_member(json::unmarshal(request).ok(), |(key, value)| {
        if json::names(&key, "questions") {
            each_member(Some(value), |(name, _)| {
                names.insert(name, ());
            });
        }
    });
    names.into_keys().collect()
}

/// Goes through what is there of an object: a value of another type has no
/// members.
fn each_member<'a>(value: Option<Value<'a>>, member: impl FnMut((String, Value<'a>))) {
    value.into_iter().flat_map(Value::members).for_each(member);
}

/// A response body brout answered with: an answer or an error.
#[derive(Default)]
struct Outcome {
    status: i64,
    model: String,
    answers: BTreeMap<String, Answer>,
    /// The type and message of an error.
    detail: Option<(String, String)>,
}

#[derive(Default)]
struct Answer {
    kind: String,
    noul: Option<f64>,
    score: Option<f64>,
    confidence: Option<f64>,
    choice: Option<String>,
}

impl Outcome {
    /// Reads what it can of body. A field of another type stays empty.
    fn of(status: i64, body: &[u8]) -> Outcome {
        let mut o = Outcome { status, ..Outcome::default() };
        each_member(json::unmarshal(body).ok(), |(key, value)| match key.as_str() {
            k if json::names(k, "model") => o.model = value.string().unwrap_or_default(),
            k if json::names(k, "answers") => each_member(Some(value), |(name, value)| {
                o.answers.insert(name, Answer::of(value));
            }),
            k if json::names(k, "detail") && value.kind() == json::Kind::Object => {
                let (mut error_type, mut message) = (String::new(), String::new());
                each_member(Some(value), |(key, value)| match key.as_str() {
                    k if json::names(k, "error_type") => error_type = value.string().unwrap_or_default(),
                    k if json::names(k, "message") => message = value.string().unwrap_or_default(),
                    _ => {}
                });
                o.detail = Some((error_type, message));
            }
            _ => {}
        });
        o
    }

    fn title(&self) -> String {
        match &self.detail {
            _ if self.status == 200 => self.model.clone(),
            Some((error_type, _)) => format!("{} {error_type}", self.status),
            None => self.status.to_string(),
        }
    }

    fn cell(&self, name: &str) -> String {
        let Some(a) = self.answers.get(name) else { return "-".into() };
        match a {
            Answer { noul: Some(noul), .. } if a.kind == "noul" => format!("noul {noul:.3}"),
            Answer { choice: Some(choice), confidence: Some(confidence), .. } if a.kind == "choice" => format!("choice {choice} (confidence {confidence:.3})"),
            Answer { choice: Some(choice), .. } if a.kind == "choice" => format!("choice {choice}"),
            Answer { score: Some(score), .. } if a.kind == "score" => format!("score {score:.3}"),
            _ => a.kind.clone(),
        }
    }
}

impl Answer {
    fn of(value: Value<'_>) -> Answer {
        let mut a = Answer::default();
        let number = |value| json::float(value, &Path::Root("")).ok().flatten();
        each_member(Some(value), |(key, value)| match key.as_str() {
            k if json::names(k, "type") => a.kind = value.string().unwrap_or_default(),
            k if json::names(k, "noul") => a.noul = number(value),
            k if json::names(k, "score") => a.score = number(value),
            k if json::names(k, "confidence") => a.confidence = number(value),
            k if json::names(k, "choice") => a.choice = value.string(),
            _ => {}
        });
        a
    }
}
