//! The adapter for OpenAI's POST /v1/decisions. It translates brout's System One
//! types to OpenAI's shape and back (F2).

use bytes::Bytes;
use reqwest::Client;
use tokio_util::sync::CancellationToken;

use super::call::Endpoint;
use super::{Error, Headers, Limits, Provider, Range};
use crate::BoxFuture;
use crate::decision::{Answer, Request, Response, Type, Usage};
use crate::golang::json::{self, Encode, Kind, Path, RawMessage, Value, Writer};
use crate::golang::{self, quote};

/// OpenAI's own API. A gateway that serves the same API takes its own base URL
/// in [`Adapter::new`].
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com";

/// Measured against gpt-6-luna on 2026-10-25: 401 questions, 1 or 256 choices,
/// and 1 or 11 levels each got a 400 that names the bound. A 300-character
/// question name was accepted.
pub const LIMITS: Limits = Limits { questions: Range { min: 1, max: 400 }, choice_options: Range { min: 2, max: 255 }, score_levels: Range { min: 2, max: 10 }, name_length: 0 };

/// Calls OpenAI's decisions API.
pub struct Adapter {
    name: String, // provider name, such as "openai"; prefixes model ids in messages
    endpoint: Endpoint,
}

impl Adapter {
    /// An adapter for an endpoint that serves OpenAI's POST /v1/decisions. name
    /// is the prefix of its model ids in a routing list, such as "openai".
    /// base_url is [`DEFAULT_BASE_URL`] or a gateway's address, without
    /// /v1/decisions. headers is sent on every request, so it carries the
    /// credentials, such as Authorization: Bearer <key>. client makes the calls.
    pub fn new(name: &str, base_url: &str, headers: &Headers, client: Client) -> Adapter {
        Adapter { name: name.into(), endpoint: Endpoint::new(base_url, "/v1/decisions", headers, client) }
    }
}

impl Provider for Adapter {
    fn limits(&self) -> Limits {
        LIMITS
    }

    fn decide<'a>(&'a self, ctx: &'a CancellationToken, model: &'a str, request: &'a Request) -> BoxFuture<'a, Result<Response, Error>> {
        Box::pin(async move {
            let model_id = format!("{}/{model}", self.name);
            let body = json::encode(&Body { model, request });
            let answered = self.endpoint.post(ctx, &model_id, body, |value, _| OpenAiResponse::decode(value), error_message).await?;
            let refused = answered.refused();
            if !refused.is_empty() {
                // D12: a refusal is a rejection, a second provider would hide it.
                let message = format!("{model_id} refused to answer {}", quote_all(&refused));
                return Err(Error { unavailable: false, status: 422, message });
            }
            Ok(answered.translate(request))
        })
    }
}

/// The request side of /v1/decisions.
struct Body<'a> {
    model: &'a str,
    request: &'a Request,
}

impl Encode for Body<'_> {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            w.key("model").string(self.model);
            let state = &self.request.state;
            w.key("input");
            match state.first() {
                Some(b'{') => input_json(w, |w| w.raw(state)),
                // input_json data must be an object or an array of objects; an
                // array of strings is a 400. Every array goes wrapped, so the
                // rule is one.
                Some(b'[') => input_json(w, |w| w.object(|w| w.key("state").raw(state))),
                _ => w.raw(state),
            }
            w.key("questions").array(|w| {
                for (name, q) in &self.request.questions {
                    w.object(|w| {
                        w.key("name").string(name);
                        // /v1/decisions has no criteria for a predicate.
                        let (kind, instructions) = match q.kind {
                            Type::Noul => ("predicate", noul_instructions(&q.instructions, q.true_false.as_ref())),
                            _ => (q.kind.as_str(), text(&q.instructions)),
                        };
                        w.key("type").string(kind);
                        w.key("instructions").string(&instructions); // required, "" is accepted
                        if q.kind == Type::Choice && !q.choices.is_empty() {
                            w.key("choices").array(|w| q.choices.iter().for_each(|c| described(w, "value", &c.name, &c.description)));
                        }
                        if q.kind == Type::Score && !q.levels.is_empty() {
                            w.key("levels").array(|w| q.levels.iter().enumerate().for_each(|(i, d)| described(w, "label", &i.to_string(), d)));
                        }
                    });
                }
            });
        });
    }
}

fn input_json(w: &mut Writer, data: impl FnOnce(&mut Writer)) {
    w.array(|w| {
        w.object(|w| {
            w.key("role").string("user");
            w.key("content").array(|w| {
                w.object(|w| {
                    w.key("type").string("input_json");
                    data(w.key("data"));
                });
            });
        });
    });
}

fn noul_instructions(instructions: &RawMessage, criteria: Option<&std::collections::BTreeMap<String, RawMessage>>) -> String {
    let mut out = text(instructions);
    let Some(criteria) = criteria else { return out };
    for v in ["true", "false"] {
        let description = criteria.get(v).map(text).unwrap_or_default();
        if !description.is_empty() {
            out.push_str(&format!("\n\n{v} means: {description}"));
        }
    }
    out.strip_prefix("\n\n").map(str::to_string).unwrap_or(out)
}

fn described(w: &mut Writer, key: &str, name: &str, description: &RawMessage) {
    w.object(|w| {
        w.key(key).string(name);
        let description = text(description);
        if !description.is_empty() {
            w.key("description").string(&description);
        }
    });
}

/// Renders a System One description or instructions as OpenAI's text: a string
/// as is, null or absent as "", anything else as compact JSON.
fn text(raw: &RawMessage) -> String {
    match json::unmarshal(raw) {
        Ok(value) if value.kind() == Kind::Null => String::new(),
        Ok(value) => value.string().unwrap_or_else(|| json::compacted(value)),
        Err(_) => golang::text(raw),
    }
}

/// The response side of /v1/decisions, as captured live in testdata.
#[derive(Default)]
struct OpenAiResponse {
    model: String,
    answers: Vec<OpenAiAnswer>,
    usage: Usage,
}

#[derive(Default)]
struct OpenAiAnswer {
    name: String,
    kind: String,
    probability: Option<f64>, // predicate
    choice: Option<String>,
    score: Option<f64>,
    confidence: Option<f64>,
    probabilities: Vec<Probability>,
}

#[derive(Default)]
struct Probability {
    value: String, // the choice; "" for a score, whose value is the level index
    label: String, // score only
    probability: f64,
}

impl OpenAiResponse {
    fn decode(value: Value<'_>) -> Result<OpenAiResponse, String> {
        let mut out = OpenAiResponse::default();
        let root = Path::Root("openai.response");
        json::members(value, &root, "openai.response", |key, value, path| {
            if json::names(&key, "model") {
                json::string(value, path, "string", &mut out.model)?;
            } else if json::names(&key, "answers") {
                json::elements(value, path, "[]openai.answer", &mut out.answers, |value, path, answer| answer.decode(value, path))?;
            } else if json::names(&key, "usage") {
                let go_type = "struct { InputTokens int \"json:\\\"input_tokens\\\"\"; OutputTokens int \"json:\\\"output_tokens\\\"\" }";
                json::members(value, path, go_type, |key, value, path| {
                    if json::names(&key, "input_tokens") {
                        json::int(value, path, &mut out.usage.input_tokens)?;
                    } else if json::names(&key, "output_tokens") {
                        json::int(value, path, &mut out.usage.output_tokens)?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        })?;
        Ok(out)
    }

    fn refused(&self) -> Vec<&str> {
        self.answers.iter().filter(|a| a.kind == "refusal").map(|a| a.name.as_str()).collect()
    }

    /// Maps the answers back to System One. An answer whose type does not match
    /// its question is passed on as is; the router rejects it.
    fn translate(self, request: &Request) -> Response {
        let answers = self.answers.into_iter().map(|a| {
            let mut out = Answer { confidence: a.confidence, ..Answer::default() };
            match a.kind.as_str() {
                "predicate" => {
                    out.kind = Type::Noul;
                    out.noul = a.probability;
                }
                "choice" => {
                    out.choice = a.choice;
                    out.probabilities = a.probabilities.into_iter().map(|p| (p.value, p.probability)).collect();
                    out.kind = Type::Choice;
                }
                "score" => {
                    out.score = a.score;
                    out.probabilities = a.probabilities.into_iter().map(|p| (p.label, p.probability)).collect();
                    // Levels are labeled by index, so the legend is the
                    // request's criteria.
                    let levels = request.questions.get(&a.name).map(|q| q.levels.as_slice()).unwrap_or_default();
                    out.legend = levels.iter().enumerate().map(|(i, d)| (i.to_string(), d.clone())).collect();
                    out.kind = Type::Score;
                }
                _ => out.kind = a.kind.into(),
            }
            (a.name, out)
        });
        Response { model: self.model, answers: answers.collect(), usage: self.usage }
    }
}

impl OpenAiAnswer {
    fn decode(&mut self, value: Value<'_>, path: &Path<'_>) -> Result<(), String> {
        json::members(value, path, "openai.answer", |key, value, path| {
            match key.as_str() {
                k if json::names(k, "name") => json::string(value, path, "string", &mut self.name)?,
                k if json::names(k, "type") => json::string(value, path, "string", &mut self.kind)?,
                k if json::names(k, "probability") => self.probability = json::float(value, path)?,
                k if json::names(k, "choice") => self.choice = json::optional_string(value, path)?,
                k if json::names(k, "score") => self.score = json::float(value, path)?,
                k if json::names(k, "confidence") => self.confidence = json::float(value, path)?,
                k if json::names(k, "probabilities") => json::elements(value, path, "[]openai.probability", &mut self.probabilities, |value, path, p| p.decode(value, path))?,
                _ => {}
            }
            Ok(())
        })?;
        Ok(())
    }
}

impl Probability {
    fn decode(&mut self, value: Value<'_>, path: &Path<'_>) -> Result<(), String> {
        json::members(value, path, "openai.probability", |key, value, path| {
            if json::names(&key, "value") {
                self.value = value.string().unwrap_or_default();
            } else if json::names(&key, "label") {
                json::string(value, path, "string", &mut self.label)?;
            } else if json::names(&key, "probability")
                && let Some(p) = json::float(value, path)?
            {
                self.probability = p;
            }
            Ok(())
        })?;
        Ok(())
    }
}

/// Quotes OpenAI's {"error": {"message": ...}}, or the raw body.
fn error_message(raw: &Bytes) -> String {
    let (mut message, mut code) = (String::new(), String::new());
    let read = json::unmarshal(raw).and_then(|body| {
        let root = Path::Root("");
        json::members(body, &root, "struct", |key, value, path| {
            if json::names(&key, "error") {
                json::members(value, path, "struct", |key, value, path| {
                    if json::names(&key, "message") {
                        json::string(value, path, "string", &mut message)?;
                    } else if json::names(&key, "code") {
                        json::string(value, path, "string", &mut code)?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        })
    });
    match (read, message.is_empty(), code.is_empty()) {
        (Err(_), _, _) | (_, true, _) => golang::text(raw).trim().into(),
        (Ok(_), false, true) => message,
        (Ok(_), false, false) => format!("{code}: {message}"),
    }
}

fn quote_all(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| quote(n)).collect();
    format!("question{} {}", if names.len() == 1 { "" } else { "s" }, quoted.join(", "))
}
