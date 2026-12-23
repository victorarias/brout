//! brout reload and brout test, which ask the running brout serve.

use std::net::IpAddr;

use brout::golang::json::{self, Encode, Path as At, Value, Writer, marshal};
use brout::golang::{quote, text};
use brout::provider::{cause, client};
use bytes::Bytes;
use http::HeaderMap;
use tokio_util::sync::CancellationToken;

use crate::flags::Flags;
use crate::{config, print};

/// Asks the running brout serve to read its config file again, so a hand edit
/// applies with no restart.
pub async fn reload(ctx: &CancellationToken, args: &[String]) -> Result<(), String> {
    let mut flags = Flags::new("reload").text("url", String::new(), "the running brout (default: the config's listen)");
    if !flags.parse_all(args)?.is_empty() {
        return Err("usage: brout reload [--config path] [--url http://host:port]".into());
    }
    let mut routing: Vec<String> = Vec::new();
    let url = manage(ctx, &flags, "/v1/config/reload", Vec::new(), |key, value, path| {
        if json::names(key, "routing") { json::elements(value, path, "[]string", &mut routing, |value, path, id| json::string(value, path, "string", id)) } else { Ok(()) }
    });
    let url = url.await?;
    let routing = if routing.is_empty() { "the routing list is empty".into() } else { format!("routing {}", routing.join(", ")) };
    print(&format!("brout at {url} reloaded its config; {routing}\n"));
    Ok(())
}

struct TestRequest<'a>(&'a str);

impl Encode for TestRequest<'_> {
    fn encode(&self, w: &mut Writer) {
        w.object(|w| w.key("model").string(self.0));
    }
}

/// Asks the running brout serve to send one small question to one model, and fails
/// when the model does not answer.
pub async fn test(ctx: &CancellationToken, args: &[String]) -> Result<(), String> {
    let mut flags = Flags::new("test").text("url", String::new(), "the running brout (default: the config's listen)");
    let models = flags.parse_all(args)?;
    let [model] = models.as_slice() else {
        return Err("usage: brout test <model id>, such as brout test typesafe/jev-latest".into());
    };
    let (mut answered, mut error, mut duration) = (String::new(), String::new(), 0);
    let asked = manage(ctx, &flags, "/v1/config/test", marshal(&TestRequest(model)), |key, value, path| match key {
        k if json::names(k, "model") => json::string(value, path, "string", &mut answered),
        k if json::names(k, "error") => json::string(value, path, "string", &mut error),
        k if json::names(k, "duration_ms") => json::int(value, path, &mut duration),
        _ => Ok(()),
    });
    asked.await?;
    if !error.is_empty() {
        return Err(error); // it names the model, and the status when there was one
    }
    print(&format!("{answered} answered in {duration}ms\n"));
    Ok(())
}

/// POSTs body, JSON or empty, to path on the running brout serve and gives each
/// member of its answer to member. The server is --url, or the listen of the
/// config. It returns the server's address, and an error with the server's
/// message when it refuses.
async fn manage(ctx: &CancellationToken, flags: &Flags, path: &str, body: Vec<u8>, mut member: impl FnMut(&str, Value<'_>, &At<'_>) -> Result<(), String>) -> Result<String, String> {
    let url = match flags.get("url") {
        "" => listen_url(&config::load_client(&flags.config())?.listen),
        url => url.to_string(),
    };
    let answer = post(ctx, &format!("{url}{path}"), body, HeaderMap::new()).await;
    let answer = answer.map_err(|err| format!("the running brout serve at {url} did not answer: {err}"))?;
    if answer.status != 200 {
        let message = refusal(&answer.body).unwrap_or_else(|| text(answer.body.trim_ascii()));
        return Err(format!("brout at {url} answered {}: {message}", answer.status));
    }
    let read = json::unmarshal(&answer.body).and_then(|value| json::members(value, &At::Root(""), "struct", |key, value, path| member(&key, value, path)));
    read.map_err(|err| format!("brout at {url} answered with a body brout cannot read: {err}"))?;
    Ok(url)
}

/// The message of brout's error body.
fn refusal(body: &[u8]) -> Option<String> {
    let mut message = None;
    let read = json::members(json::unmarshal(body).ok()?, &At::Root(""), "struct", |key, value, path| {
        if json::names(&key, "detail") {
            let mut text = String::new();
            let some = json::members(value, path, "struct", |key, value, path| if json::names(&key, "message") { json::string(value, path, "string", &mut text) } else { Ok(()) })?;
            message = some.then_some(text);
        }
        Ok(())
    });
    read.ok()?;
    message
}

/// What a server answered.
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// POSTs JSON to url. The management API refuses a POST that does not say it is
/// JSON. The error names the url, as Go's client does.
pub async fn post(ctx: &CancellationToken, url: &str, body: Vec<u8>, headers: HeaderMap) -> Result<Answer, String> {
    let call = async {
        let request = client()?.post(url).header("Content-Type", "application/json").headers(headers).body(body);
        let response = request.send().await.map_err(|err| cause(&err))?;
        let (status, headers) = (response.status().as_u16(), response.headers().clone());
        let body = response.bytes().await.map_err(|err| cause(&err))?;
        Ok(Answer { status, headers, body })
    };
    let answer = tokio::select! {
        answer = call => answer,
        () = ctx.cancelled() => Err("context canceled".to_string()),
    };
    answer.map_err(|err| format!("Post {}: {err}", quote(url)))
}

/// The URL a client command calls for the config's listen. A listen on every
/// address, such as "0.0.0.0:7979" or ":7979", is called on 127.0.0.1, because the
/// management API answers only a Host that names loopback.
pub fn listen_url(listen: &str) -> String {
    let Some((host, port)) = brout::server::split_host_port(listen) else { return format!("http://{listen}") };
    if host.is_empty() || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified()) {
        return format!("http://127.0.0.1:{port}");
    }
    if host.contains(':') { format!("http://[{host}]:{port}") } else { format!("http://{host}:{port}") }
}
