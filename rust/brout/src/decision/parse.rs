use std::collections::BTreeMap;

use super::{Choice, Error, Question, RawMessage, Request, Type};
use crate::golang::json::{self, Path, Value};
use crate::golang::{quote, text};

fn invalid(message: String) -> Error {
    Error::new(422, "invalid_request", message)
}

fn unsupported(message: String) -> Error {
    Error::new(422, "unsupported", message)
}

/// Reads a System One request body. It rejects what brout cannot route:
/// malformed JSON, unknown fields, and images or box questions (D7).
pub fn parse(body: &RawMessage) -> Result<Request, Error> {
    let top = json::unmarshal(body)
        .and_then(object)
        .map_err(|err| invalid(format!("the body is not a JSON object: {err}")))?
        .ok_or_else(|| invalid("the body is not a JSON object: null".into()))?;
    for k in top.keys() {
        match k.as_str() {
            "model" | "state" | "questions" => {}
            "assets" | "images" => return Err(unsupported(format!("brout v1 routes text and JSON state only; the request has {}", quote(k)))),
            _ => return Err(invalid(format!("unknown field {}; a request has model, state and questions", quote(k)))),
        }
    }

    let mut request = Request::default();
    if let Some(model) = given(&top, "model") {
        request.model = model.string().ok_or_else(|| invalid(format!("model must be a string, got {}", text(model.raw()))))?;
        if request.model == "auto" {
            request.model.clear();
        }
    }

    let state = given(&top, "state").ok_or_else(|| invalid("state is required".into()))?;
    if !matches!(state.kind(), json::Kind::String | json::Kind::Object | json::Kind::Array) {
        return Err(invalid(format!("state must be a string, object or array, got {}", text(state.raw()))));
    }
    request.state = state.message(body);

    let questions = given(&top, "questions").ok_or_else(|| invalid("questions is required".into()))?;
    let questions = object(questions).map_err(|err| invalid(format!("questions must be an object of named questions: {err}")))?;
    for (name, value) in questions.unwrap_or_default() {
        let question = parse_question(&name, value, body)?;
        request.questions.insert(name, question);
    }
    Ok(request)
}

fn parse_question(name: &str, value: Value<'_>, body: &RawMessage) -> Result<Question, Error> {
    let name = quote(name);
    let Ok(Some(fields)) = object(value) else {
        return Err(invalid(format!("question {name} must be an object")));
    };
    if let Some(k) = fields.keys().find(|k| !matches!(k.as_str(), "type" | "instructions" | "criteria")) {
        return Err(invalid(format!("question {name} has unknown field {}; a question has type, instructions and criteria", quote(k))));
    }

    let kind = match fields.get("type") {
        Some(kind) if kind.kind() == json::Kind::Null => Some(String::new()),
        kind => kind.and_then(|kind| kind.string()),
    };
    let kind = kind.ok_or_else(|| invalid(format!("question {name} needs a type: noul, choice or score")))?;
    let mut q = Question { kind: kind.into(), ..Question::default() };
    if let Some(instructions) = given(&fields, "instructions") {
        q.instructions = instructions.message(body);
    }
    let criteria = given(&fields, "criteria");
    match &q.kind {
        Type::Noul => {
            let Some(criteria) = criteria else { return Ok(q) };
            let Ok(Some(criteria)) = object(criteria) else {
                return Err(invalid(format!("noul question {name}: criteria must be an object with \"true\" and \"false\"")));
            };
            if let Some(k) = criteria.keys().find(|k| !matches!(k.as_str(), "true" | "false")) {
                return Err(invalid(format!("noul question {name}: criteria has {}; it takes only \"true\" and \"false\"", quote(k))));
            }
            q.true_false = Some(criteria.into_iter().map(|(k, v)| (k, v.message(body))).collect());
        }
        Type::Choice => match criteria {
            Some(criteria) if criteria.kind() == json::Kind::Object => {
                // Read in body order, which object would not keep.
                q.choices = criteria.members().map(|(name, v)| Choice { name, description: description(v, body) }).collect();
            }
            _ => return Err(invalid(format!("choice question {name}: criteria must be an object of choice names to descriptions"))),
        },
        Type::Score => match criteria {
            Some(criteria) if criteria.kind() == json::Kind::Array => q.levels = criteria.elements().map(|v| v.message(body)).collect(),
            _ => return Err(invalid(format!("score question {name}: criteria must be an array of level descriptions"))),
        },
        Type::Other(kind) if kind == "box" => return Err(unsupported(format!("brout v1 does not route box questions; question {name} is a box"))),
        Type::Other(kind) => return Err(invalid(format!("question {name} has type {}; brout routes noul, choice and score", quote(kind)))),
    }
    Ok(q)
}

/// An option's description: empty for null.
fn description(value: Value<'_>, body: &RawMessage) -> RawMessage {
    if value.kind() == json::Kind::Null { RawMessage::new() } else { value.message(body) }
}

/// The members of an object by name, and None for null. The last of a repeated
/// name counts.
fn object(value: Value<'_>) -> Result<Option<BTreeMap<String, Value<'_>>>, String> {
    let mut members = BTreeMap::new();
    let go_type = "map[string]jsontext.Value";
    let some = json::members(value, &Path::Root(go_type), go_type, |name, value, _| {
        members.insert(name, value);
        Ok(())
    })?;
    Ok(some.then_some(members))
}

/// A member that is there and not null.
fn given<'a>(members: &BTreeMap<String, Value<'a>>, name: &str) -> Option<Value<'a>> {
    members.get(name).copied().filter(|v| v.kind() != json::Kind::Null)
}
