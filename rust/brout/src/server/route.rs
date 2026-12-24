//! What Go's net/http does with a request before a handler sees it: it refuses one
//! without a good Host, and redirects a path that is not clean.

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_TYPE, HOST, HeaderValue, LOCATION};
use http::{Method, StatusCode, Version};
use http_body_util::Full;
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};

use super::Response;
use crate::golang::text;

pub enum Target {
    Path(Path),
    /// The answer to a request that has no path to route by, such as one that
    /// sends the caller to the clean path.
    Answered(Response),
}

/// A request's path: its segments to route by, and all of it to name in an
/// answer.
pub struct Path {
    pub segments: Vec<String>,
    pub text: String,
}

/// Reads where a request goes. An error is the answer to a request that Go's
/// server does not hand on.
pub fn target(head: &http::request::Parts) -> Result<Target, Response> {
    let mut hosts = head.headers.get_all(HOST).iter();
    match (hosts.next(), hosts.next()) {
        (None, _) if head.version == Version::HTTP_11 => return Err(bad_request(": missing required Host header")),
        (_, Some(_)) => return Err(bad_request(": too many Host headers")),
        (Some(host), None) if !host.as_bytes().iter().all(|c| c.is_ascii_alphanumeric() || b"!$%&()*+,-.:;='[]_~".contains(c)) => {
            return Err(bad_request(": malformed Host header"));
        }
        _ => {}
    }
    let escaped = head.uri.path();
    if escaped == "*" {
        let mut response = Response::default();
        if head.method == Method::OPTIONS {
            return Err(response);
        }
        *response.status_mut() = StatusCode::BAD_REQUEST;
        return Ok(Target::Answered(response));
    }
    let Some(decoded) = unescape(escaped) else { return Err(bad_request("")) };
    let clean = clean(escaped);
    if clean != escaped && head.method != Method::CONNECT {
        return Ok(Target::Answered(moved(&head.method, &clean, head.uri.query())));
    }
    let segments = clean.split('/').skip(1).map(|s| unescape(s).unwrap_or_default()).collect();
    Ok(Target::Path(Path { segments, text: decoded }))
}

fn bad_request(why: &str) -> Response {
    let mut response = Response::new(Full::new(Bytes::from(format!("400 Bad Request{why}"))));
    *response.status_mut() = StatusCode::BAD_REQUEST;
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    response.headers_mut().insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

/// Decodes a path; None when a % has no two digits after it.
fn unescape(path: &str) -> Option<String> {
    let good = path.split('%').skip(1).all(|after| after.len() >= 2 && after.as_bytes()[..2].iter().all(u8::is_ascii_hexdigit));
    good.then(|| text(&percent_decode_str(path).collect::<Vec<u8>>()))
}

/// The path without empty, . and .. segments, and with the slash it ends in.
fn clean(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    let end = if path.ends_with('/') && !segments.is_empty() { "/" } else { "" };
    format!("/{}{end}", segments.join("/"))
}

/// What a URL's path can hold as it is. A path already has its other characters
/// escaped, except those that its caller should have.
const PATH: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>').add(b'\\').add(b'^').add(b'`').add(b'{').add(b'|').add(b'}');

fn moved(method: &Method, path: &str, query: Option<&str>) -> Response {
    let query = query.map(|q| format!("?{q}")).unwrap_or_default();
    let location = format!("{}{query}", utf8_percent_encode(path, PATH));
    let shown = location.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&#34;").replace('\'', "&#39;");
    let body = if method == Method::GET { format!("<a href=\"{shown}\">Temporary Redirect</a>.\n\n") } else { String::new() };
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
    if matches!(*method, Method::GET | Method::HEAD) {
        response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    }
    if let Ok(location) = HeaderValue::from_str(&location) {
        response.headers_mut().insert(LOCATION, location);
    }
    response
}
