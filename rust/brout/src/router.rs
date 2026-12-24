//! Picks the model for a request: the one the caller named, or the routing list
//! in order, failing over when an attempt is unavailable.
//!
//! To route to TypeSafe alone, with no config file:
//!
//! ```
//! use std::{sync::Arc, time::Duration};
//! use brout::provider::{Provider, systemone::{Adapter, TYPE_SAFE}};
//! use brout::router::{RealClock, Router};
//!
//! # let headers = Default::default();
//! let typesafe: Arc<dyn Provider> = Arc::new(Adapter::new("typesafe", TYPE_SAFE, &headers, reqwest::Client::new()));
//! let router = Router::new([("typesafe".to_string(), typesafe)].into(), vec!["typesafe/jev-latest".into()], Duration::from_secs(4), Arc::new(RealClock));
//! // let (result, attempts) = router.decide(&ctx, request).await;
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;

use crate::BoxFuture;
use crate::decision::{self, Request, Response};
use crate::golang::{duration_string, quote};
use crate::provider::{self, Provider};

/// The HTTP status brout records for a request whose caller went away.
pub const STATUS_CANCELED: u16 = 499;

/// Decides requests. It holds no state between requests, and many tasks may
/// call decide at once.
pub struct Router {
    providers: BTreeMap<String, Arc<dyn Provider>>,
    routing: Vec<String>,
    timeout: Duration,
    clock: Arc<dyn Clock>,
}

/// The time source for attempt durations and the attempt timeout. Use
/// [`RealClock`] outside tests.
pub trait Clock: Send + Sync {
    fn now(&self) -> SystemTime;

    /// A timer that starts at this call and is ready after d. Dropping it stops
    /// it.
    fn after(&self, d: Duration) -> BoxFuture<'static, ()>;
}

/// The wall clock.
pub struct RealClock;

impl Clock for RealClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn after(&self, d: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(d))
    }
}

/// One call to one provider, as decide reports it for logging.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Attempt {
    /// The model id.
    pub model: String,
    /// The provider's status; 0 for a transport error or timeout.
    pub status: u16,
    /// Empty on success.
    pub error: String,
    pub duration: Duration,
}

/// An attempt's failure, and whether the attempt timeout ended it.
struct Failed {
    error: provider::Error,
    timed_out: bool,
}

/// What decide returns: the answer or error, and every attempt it made, also on
/// failure.
pub type Decided = (Result<Response, decision::Error>, Vec<Attempt>);

impl Router {
    /// providers is keyed by provider name, and routing holds model ids
    /// "<provider>/<model>" for auto requests, tried in order. A routing id
    /// whose provider is not in providers makes decide panic, so the caller
    /// checks that. timeout bounds each attempt, not the whole request.
    pub fn new(providers: BTreeMap<String, Arc<dyn Provider>>, routing: Vec<String>, timeout: Duration, clock: Arc<dyn Clock>) -> Router {
        Router { providers, routing, timeout, clock }
    }

    /// The routing list, the model ids an auto request tries.
    pub fn routing(&self) -> &[String] {
        &self.routing
    }

    /// Answers request: the model it names, or the first model in the routing
    /// list that fits and is available. The kind of an error is no_model_fits,
    /// unknown_model, limit, rejected, unavailable or canceled. Cancel ctx when
    /// the caller goes away, and decide returns canceled with the attempts so
    /// far; dropping the future instead loses them.
    pub async fn decide(&self, ctx: &CancellationToken, request: &Request) -> Decided {
        if !request.model.is_empty() {
            return self.decide_named(ctx, request).await;
        }

        let (mut fits, mut reasons) = (Vec::new(), Vec::new());
        for id in &self.routing {
            let (name, _) = cut(id);
            match self.providers[name].limits().check(id, request) {
                Some(why) => reasons.push(why),
                None => fits.push(id),
            }
        }
        if fits.is_empty() {
            let message = match reasons.is_empty() {
                true => "the routing list is empty".into(),
                false => format!("no model in the routing list takes this request: {}", reasons.join("; ")),
            };
            return (Err(decision::Error::new(422, "no_model_fits", message)), Vec::new());
        }

        let mut attempts = Vec::new();
        for id in fits {
            let (result, attempt) = self.attempt(ctx, id, request).await;
            attempts.push(attempt);
            let error = match result {
                Ok(response) => return (Ok(response), attempts),
                Err(failed) => failed.error,
            };
            if ctx.is_cancelled() {
                return (Err(canceled()), attempts);
            }
            if !error.unavailable {
                return (Err(decision::Error::new(error.status, "rejected", error.message)), attempts);
            }
        }
        let failed: Vec<&str> = attempts.iter().map(|a| a.error.as_str()).collect();
        let message = format!("every model in the routing list was unavailable: {}", failed.join("; "));
        (Err(decision::Error::new(503, "unavailable", message)), attempts)
    }

    async fn decide_named(&self, ctx: &CancellationToken, request: &Request) -> Decided {
        let refused = |kind, message| (Err(decision::Error::new(422, kind, message)), Vec::new());
        let id = &request.model;
        let (name, model) = cut(id);
        let Some(model) = model else {
            let message = format!("model {} is not a model id; brout names models <provider>/<model>, such as {}", quote(id), self.suggest(id));
            return refused("unknown_model", message);
        };
        let provider = match self.providers.get(name) {
            Some(provider) if !model.is_empty() => provider,
            _ => {
                let names: Vec<&str> = self.providers.keys().map(String::as_str).collect();
                let message = format!("model {} names provider {}, which is not configured; configured providers: {}", quote(id), quote(name), names.join(", "));
                return refused("unknown_model", message);
            }
        };
        if let Some(why) = provider.limits().check(id, request) {
            return refused("limit", why);
        }

        let (result, attempt) = self.attempt(ctx, id, request).await;
        let error = match result {
            Ok(response) => return (Ok(response), vec![attempt]),
            Err(_) if ctx.is_cancelled() => canceled(),
            Err(Failed { error, .. }) if !error.unavailable => decision::Error::new(error.status, "rejected", error.message),
            Err(Failed { error, timed_out }) => {
                let status = match error.status {
                    _ if timed_out => 504,
                    0 => 502,
                    status => status,
                };
                decision::Error::new(status, "unavailable", error.message)
            }
        };
        (Err(error), vec![attempt])
    }

    /// Makes one call, bounded by the attempt timeout.
    async fn attempt(&self, ctx: &CancellationToken, id: &str, request: &Request) -> (Result<Response, Failed>, Attempt) {
        let (name, model) = cut(id);
        let model = model.unwrap_or_default();
        let call_ctx = ctx.child_token();
        let timer = self.clock.after(self.timeout);
        let start = self.clock.now();
        let mut fired = false;
        let result = {
            let mut call = self.providers[name].decide(&call_ctx, model, request);
            tokio::select! {
                biased;
                result = &mut call => result,
                () = timer => {
                    fired = true;
                    call_ctx.cancel();
                    call.await // it ends soon now, and with a real answer if that came first
                }
            }
        };
        let mut attempt = Attempt { model: id.into(), duration: self.clock.now().duration_since(start).unwrap_or_default(), ..Attempt::default() };
        let result = result.and_then(|response| match response.unanswered(request) {
            Some(why) => Err(provider::Error::unavailable(format!("{id} answered 200 but {why}"))),
            None => Ok(response),
        });
        let mut error = match result {
            Ok(mut response) => {
                attempt.status = 200;
                let answered = if response.model.is_empty() { model } else { &response.model };
                response.model = format!("{name}/{answered}");
                return (Ok(response), attempt);
            }
            Err(error) => error,
        };
        let timed_out = error.status == 0 && fired && !ctx.is_cancelled();
        if timed_out {
            let after = duration_string(i64::try_from(self.timeout.as_nanos()).unwrap_or(i64::MAX));
            error = provider::Error::unavailable(format!("{id} did not answer within {after}"));
        }
        attempt.status = error.status;
        attempt.error = error.message.clone();
        (Err(Failed { error, timed_out }), attempt)
    }

    /// Proposes model ids for a bare model name, one per provider.
    fn suggest(&self, model: &str) -> String {
        let ids: Vec<String> = self.providers.keys().map(|name| format!("{name}/{model}")).collect();
        if ids.is_empty() { format!("typesafe/{model}") } else { ids.join(" or ") }
    }
}

fn canceled() -> decision::Error {
    decision::Error::new(STATUS_CANCELED, "canceled", "the caller went away before an answer arrived")
}

/// Splits a model id at its first slash: the provider, and the model if there is
/// a slash.
pub(crate) fn cut(id: &str) -> (&str, Option<&str>) {
    match id.split_once('/') {
        Some((name, model)) => (name, Some(model)),
        None => (id, None),
    }
}
