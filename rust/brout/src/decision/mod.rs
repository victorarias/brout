//! brout's System One request and response types.
//!
//! A request is parsed once, with [`parse`], into these types, and every provider
//! adapter works from them. A router's decide takes a [`Request`] and returns a
//! [`Response`] or an [`Error`].
//!
//! To ask one question, build the Request directly:
//!
//! ```
//! use brout::decision::{Question, Request, Type};
//!
//! let request = Request {
//!     state: r#""I was charged twice.""#.into(),
//!     questions: [("billing".to_string(), Question {
//!         kind: Type::Noul,
//!         instructions: r#""Is this about billing?""#.into(),
//!         ..Question::default()
//!     })].into(),
//!     ..Request::default()
//! };
//! ```
//!
//! The model is empty for an auto request. Answers come back in
//! [`Response::answers`], by question name.

mod parse;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

pub use parse::parse;

pub use crate::golang::json::{Encode, RawMessage, encode};
use crate::golang::json::{self, Path, Value, Writer};
use crate::golang::quote;

/// The type of a question and of its answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Type {
    /// Answered with a probability, [`Answer::noul`].
    Noul,
    /// Answered with one option's name, [`Answer::choice`].
    Choice,
    /// Answered with a level, [`Answer::score`].
    Score,
    /// A type brout does not route. A provider's answer can have one.
    Other(String),
}

impl Default for Type {
    fn default() -> Self {
        Type::Other(String::new())
    }
}

impl From<String> for Type {
    fn from(name: String) -> Self {
        match name.as_str() {
            "noul" => Type::Noul,
            "choice" => Type::Choice,
            "score" => Type::Score,
            _ => Type::Other(name),
        }
    }
}

impl Type {
    pub fn as_str(&self) -> &str {
        match self {
            Type::Noul => "noul",
            Type::Choice => "choice",
            Type::Score => "score",
            Type::Other(name) => name,
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A parsed System One request.
#[derive(Clone, Debug, Default)]
pub struct Request {
    /// "" for an auto request, otherwise what the caller sent.
    pub model: String,
    /// Sent on as the caller wrote it. It must hold a JSON value.
    pub state: RawMessage,
    pub questions: BTreeMap<String, Question>,
}

/// One named question of a request.
#[derive(Clone, Debug, Default)]
pub struct Question {
    pub kind: Type,
    /// Empty, or a string, object or array.
    pub instructions: RawMessage,
    /// For a noul: the descriptions of "true" and "false", or None.
    pub true_false: Option<BTreeMap<String, RawMessage>>,
    /// For a choice: its options in body order.
    pub choices: Vec<Choice>,
    /// For a score: the index is the level.
    pub levels: Vec<RawMessage>,
}

/// One option of a choice question.
#[derive(Clone, Debug, Default)]
pub struct Choice {
    pub name: String,
    /// A string, object or array, or empty for none.
    pub description: RawMessage,
}

/// A System One answer.
#[derive(Clone, Debug, Default)]
pub struct Response {
    /// The model id that answered, such as "typesafe/jev-1.13.0".
    pub model: String,
    pub answers: BTreeMap<String, Answer>,
    pub usage: Usage,
}

/// The tokens a call used.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub input_tokens: i64,
    pub output_tokens: i64,
}

/// The answer to one question.
#[derive(Clone, Debug, Default)]
pub struct Answer {
    pub kind: Type,
    pub noul: Option<f64>,
    pub choice: Option<String>,
    pub score: Option<f64>,
    pub confidence: Option<f64>,
    pub legend: BTreeMap<String, RawMessage>,
    pub probabilities: BTreeMap<String, f64>,
}

impl Response {
    /// Why self does not answer every question of request with the question's
    /// type, or None when it does.
    pub fn unanswered(&self, request: &Request) -> Option<String> {
        request.questions.iter().find_map(|(name, q)| {
            let Some(a) = self.answers.get(name) else {
                return Some(format!("no answer for question {}", quote(name)));
            };
            if a.kind != q.kind {
                return Some(format!("the answer for {} question {} has type {}", q.kind, quote(name), quote(a.kind.as_str())));
            }
            let missing = match q.kind {
                Type::Noul => a.noul.is_none(),
                Type::Choice => a.choice.is_none(),
                Type::Score => a.score.is_none(),
                Type::Other(_) => false,
            };
            missing.then(|| format!("the answer for {} question {} has no {} value", q.kind, quote(name), q.kind))
        })
    }

    /// Reads a System One response from the message data.
    pub(crate) fn decode(value: Value<'_>, data: &RawMessage) -> Result<Response, String> {
        let mut out = Response::default();
        let root = Path::Root("decision.Response");
        json::members(value, &root, "decision.Response", |key, value, path| {
            if json::names(&key, "model") {
                json::string(value, path, "string", &mut out.model)?;
            } else if json::names(&key, "answers") {
                let some = json::members(value, path, "map[string]decision.Answer", |name, value, path| {
                    out.answers.insert(name, Answer::decode(value, path, data)?);
                    Ok(())
                })?;
                if !some {
                    out.answers.clear();
                }
            } else if json::names(&key, "usage") {
                json::members(value, path, "decision.Usage", |key, value, path| {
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
}

impl Answer {
    fn decode(value: Value<'_>, path: &Path<'_>, data: &RawMessage) -> Result<Answer, String> {
        let mut out = Answer::default();
        json::members(value, path, "decision.Answer", |key, value, path| {
            match key.as_str() {
                k if json::names(k, "type") => {
                    let mut kind = out.kind.to_string();
                    json::string(value, path, "decision.Type", &mut kind)?;
                    out.kind = kind.into();
                }
                k if json::names(k, "noul") => out.noul = json::float(value, path)?,
                k if json::names(k, "choice") => out.choice = json::optional_string(value, path)?,
                k if json::names(k, "score") => out.score = json::float(value, path)?,
                k if json::names(k, "confidence") => out.confidence = json::float(value, path)?,
                k if json::names(k, "legend") => {
                    let some = json::members(value, path, "map[string]jsontext.Value", |level, value, _| {
                        out.legend.insert(level, value.message(data));
                        Ok(())
                    })?;
                    if !some {
                        out.legend.clear();
                    }
                }
                k if json::names(k, "probabilities") => {
                    let some = json::members(value, path, "map[string]float64", |name, value, path| {
                        out.probabilities.insert(name, json::float(value, path)?.unwrap_or_default());
                        Ok(())
                    })?;
                    if !some {
                        out.probabilities.clear();
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

impl Encode for Response {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            w.key("model").string(&self.model);
            w.key("answers").object(|w| {
                for (name, a) in &self.answers {
                    a.encode(w.key(name));
                }
            });
            w.key("usage").object(|w| {
                w.key("input_tokens").int(self.usage.input_tokens);
                w.key("output_tokens").int(self.usage.output_tokens);
            });
        });
    }
}

impl Encode for Answer {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            w.key("type").string(self.kind.as_str());
            if let Some(f) = self.noul {
                w.key("noul").float(f);
            }
            if let Some(s) = &self.choice {
                w.key("choice").string(s);
            }
            if let Some(f) = self.score {
                w.key("score").float(f);
            }
            if let Some(f) = self.confidence {
                w.key("confidence").float(f);
            }
            if !self.legend.is_empty() {
                w.key("legend").object(|w| self.legend.iter().for_each(|(k, v)| w.key(k).raw(v)));
            }
            if !self.probabilities.is_empty() {
                w.key("probabilities").object(|w| self.probabilities.iter().for_each(|(k, v)| w.key(k).float(*v)));
            }
        });
    }
}

/// An error brout returns to its caller, in the shape
/// {"detail": {"error_type": ..., "message": ...}}.
#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub status: u16,
    pub kind: Cow<'static, str>,
    pub message: String,
}

impl Error {
    pub fn new(status: u16, kind: &'static str, message: impl Into<String>) -> Error {
        Error { status, kind: kind.into(), message: message.into() }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for Error {}

impl Encode for Error {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            w.key("detail").object(|w| {
                w.key("error_type").string(&self.kind);
                w.key("message").string(&self.message);
            });
        });
    }
}

/// The question in System One's wire form, with the choices in their order.
impl Encode for Question {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| {
            w.key("type").html_string(self.kind.as_str());
            if !self.instructions.is_empty() {
                w.key("instructions").raw(&self.instructions);
            }
            match self.kind {
                Type::Noul => {
                    if let Some(criteria) = &self.true_false {
                        w.key("criteria").object(|w| criteria.iter().for_each(|(k, v)| w.key(k).raw(v)));
                    }
                }
                Type::Choice => w.key("criteria").object(|w| self.choices.iter().for_each(|c| w.key(&c.name).raw(&c.description))),
                Type::Score => w.key("criteria").array(|w| self.levels.iter().for_each(|l| w.raw(l))),
                Type::Other(_) => {}
            }
        });
    }
}
