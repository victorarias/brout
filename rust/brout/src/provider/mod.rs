//! What brout needs from an upstream decision-model API.

mod call;
pub mod openai;
pub mod systemone;

pub use call::{cause, client, post};

use std::collections::BTreeMap;

use tokio_util::sync::CancellationToken;

use crate::BoxFuture;
use crate::decision::{Request, Response, Type};
use crate::golang::quote;

/// One upstream API, such as typesafe or subq. Build one with
/// [`systemone::Adapter::new`] or [`openai::Adapter::new`], and hand a map of
/// them, keyed by provider name, to a router.
pub trait Provider: Send + Sync {
    /// The request limits the router checks before it calls the provider.
    fn limits(&self) -> Limits;

    /// Sends request to the provider's model, the part of the model id after
    /// "<provider>/". It must return soon after ctx is cancelled, which also
    /// happens when the attempt timeout passes: the router waits for it.
    fn decide<'a>(&'a self, ctx: &'a CancellationToken, model: &'a str, request: &'a Request) -> BoxFuture<'a, Result<Response, Error>>;
}

/// The headers an adapter sends on every request, such as Authorization.
pub type Headers = BTreeMap<String, String>;

/// The request limits a provider documents (F3). A router skips a model whose
/// provider's limits reject the request.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Limits {
    pub questions: Range,
    pub choice_options: Range,
    pub score_levels: Range,
    /// The most characters in a question name; zero is unchecked.
    pub name_length: usize,
}

/// An inclusive count range. The default means unknown, which is unchecked, and
/// a max of zero means no upper bound.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Range {
    pub min: usize,
    pub max: usize,
}

impl Limits {
    /// Why model_id cannot take request, or None when it can. The message is
    /// what brout sends its caller, so it names model_id.
    pub fn check(&self, model_id: &str, request: &Request) -> Option<String> {
        self.questions.check(model_id, "questions", || "the request has".into(), request.questions.len()).or_else(|| {
            request.questions.iter().find_map(|(name, q)| {
                let length = name.chars().count();
                if self.name_length > 0 && length > self.name_length {
                    let max = self.name_length;
                    return Some(format!("{model_id} accepts question names of at most {max} characters; question {} has {length}", quote(name)));
                }
                let subject = || format!("question {} has", quote(name));
                match q.kind {
                    Type::Choice => self.choice_options.check(model_id, "choice options", subject, q.choices.len()),
                    Type::Score => self.score_levels.check(model_id, "score levels", subject, q.levels.len()),
                    _ => None,
                }
            })
        })
    }
}

impl Range {
    fn check(self, model_id: &str, what: &str, subject: impl Fn() -> String, n: usize) -> Option<String> {
        let Range { min, max } = self;
        if n < min {
            Some(format!("{model_id} needs at least {min} {what}; {} {n}", subject()))
        } else if max > 0 && n > max {
            Some(format!("{model_id} accepts at most {max} {what}; {} {n}", subject()))
        } else {
            None
        }
    }
}

/// A failed call to a provider. The router turns it into a decision::Error.
#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    /// D8: true sends an auto request on to the next model.
    pub unavailable: bool,
    /// The provider's HTTP status; 0 for a transport error or timeout.
    pub status: u16,
    /// Names the model and quotes what the provider said.
    pub message: String,
}

impl Error {
    /// A provider that gave no answer brout can use.
    pub fn unavailable(message: String) -> Error {
        Error { unavailable: true, status: 0, message }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// Reports whether a provider status sends an auto request on to the next model
/// (D8): 401, 402, 403, 429, 529 and any 5xx. Every other 4xx is a rejection: a
/// caller bug that a second provider would hide. 401 and 403 mean brout's key
/// is wrong.
pub fn unavailable(status: u16) -> bool {
    matches!(status, 401 | 402 | 403 | 429) || status >= 500
}
