//! Reads config.toml the way Go's BurntSushi/toml fills a struct: a field in any
//! case, keys nobody asked for named in the order of the text, and an error that
//! names the line and key. toml_edit does the parsing.

use toml_edit::{Item, Table, TableLike, Value};

use super::Secret;
use super::config::{Log, Provider};
use crate::golang::json::names;
use crate::golang::quote;

/// A parsed file. The keys are those that are written out, in the order of the
/// text, each with its line.
pub struct Document {
    root: Table,
    keys: Vec<Key>,
}

struct Key {
    line: usize,
    path: Vec<String>,
}

impl Document {
    pub fn parse(data: &[u8]) -> Result<Document, String> {
        let text = std::str::from_utf8(data).map_err(|err| format!("toml: line {}: invalid UTF-8 byte", line(data, err.valid_up_to())))?;
        let parsed = toml_edit::Document::parse(text).map_err(|err| {
            let at = err.span().map_or(0, |span| span.start);
            format!("toml: line {}: {}", line(data, at), err.message().trim().replace('\n', "; "))
        })?;
        let mut keys = Vec::new();
        list_keys(parsed.as_table(), &[], &mut keys);
        keys.sort_by_key(|(at, _)| *at);
        let keys = keys.into_iter().map(|(at, path)| Key { line: line(data, at), path }).collect();
        Ok(Document { root: parsed.into_table(), keys })
    }

    /// Whether the file has this top-level key, spelled exactly so.
    pub fn defines(&self, key: &str) -> bool {
        self.root.contains_key(key)
    }

    pub fn string(&self, field: &str) -> Result<Option<String>, String> {
        let mut out = None;
        for (key, item) in fields(&self.root, field) {
            out = Some(self.read_string(item, &[key])?);
        }
        Ok(out)
    }

    pub fn strings(&self, field: &str) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for (key, item) in fields(&self.root, field) {
            let list = item.as_array().ok_or_else(|| self.wrong(&[key], &incompatible(item, "slice")))?;
            let list = list.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| self.wrong(&[key], &incompatible(&Item::Value(v.clone()), "string"))));
            out = list.collect::<Result<_, _>>()?;
        }
        Ok(out)
    }

    pub fn log(&self) -> Result<Option<Log>, String> {
        let mut out = None;
        for (key, item) in fields(&self.root, "log") {
            let table = self.table(item, &[key])?;
            let mut log = Log::default();
            for (name, item) in fields(table, "enabled") {
                log.enabled = Some(item.as_bool().ok_or_else(|| self.wrong(&[key, name], &incompatible(item, "bool")))?);
            }
            for (name, item) in fields(table, "dir") {
                log.dir = Some(self.read_string(item, &[key, name])?);
            }
            out = Some(log);
        }
        Ok(out)
    }

    /// The [providers] tables by name, in the order of the text. As in Go, a
    /// value that is not a table counts as no table.
    pub fn providers(&self) -> Result<Vec<(String, Provider)>, String> {
        let mut out = Vec::new();
        for (key, item) in fields(&self.root, "providers") {
            for (name, item) in item.as_table_like().into_iter().flat_map(|t| t.iter()) {
                let mut p = Provider::default();
                for (field, item) in self.table(item, &[key, name])?.iter() {
                    let path = [key, name, field];
                    let members = || item.as_table_like().into_iter().flat_map(|t| t.iter());
                    match field {
                        f if names(f, "protocol") => p.protocol = self.read_string(item, &path)?,
                        f if names(f, "base_url") => p.base_url = self.read_string(item, &path)?,
                        f if names(f, "api_key") => p.api_key = self.secret(item, &path)?,
                        f if names(f, "api_key_env") => p.api_key_env = self.read_string(item, &path)?,
                        f if names(f, "headers") => {
                            for (header, item) in members() {
                                p.headers.insert(header.into(), self.secret(item, &[key, name, field, header])?);
                            }
                        }
                        f if names(f, "headers_env") => {
                            for (header, item) in members() {
                                p.headers_env.insert(header.into(), self.read_string(item, &[key, name, field, header])?);
                            }
                        }
                        _ => {}
                    }
                }
                out.push((name.into(), p));
            }
        }
        Ok(out)
    }

    /// The keys that no field of the config takes, as config.toml spells them.
    pub fn unknown(&self) -> Vec<String> {
        let known = |path: &[String]| {
            let is_table = |depth: usize| {
                let mut at: Option<&dyn TableLike> = Some(&self.root);
                for name in &path[..depth] {
                    at = at.and_then(|t| t.get(name)).and_then(Item::as_table_like);
                }
                at.is_some()
            };
            let any = |key: &str, of: &[&str]| of.iter().any(|field| names(key, field));
            match path {
                [top] => any(top, &["listen", "routing", "attempt_timeout", "providers", "log"]),
                [log, field] if names(log, "log") => any(field, &["enabled", "dir"]),
                [providers, _] => names(providers, "providers") && is_table(1),
                [providers, _, field] => names(providers, "providers") && is_table(2) && any(field, &["protocol", "base_url", "api_key", "api_key_env", "headers", "headers_env"]),
                [providers, _, headers, _] => names(providers, "providers") && any(headers, &["headers", "headers_env"]) && is_table(3),
                _ => false,
            }
        };
        self.keys.iter().filter(|key| !known(&key.path)).map(|key| dotted(&key.path)).collect()
    }

    fn table<'a>(&self, item: &'a Item, path: &[&str]) -> Result<&'a dyn TableLike, String> {
        item.as_table_like().ok_or_else(|| self.wrong(path, &format!("type mismatch: expected table but found {}", go_type(item))))
    }

    fn read_string(&self, item: &Item, path: &[&str]) -> Result<String, String> {
        item.as_str().map(str::to_string).ok_or_else(|| self.wrong(path, &incompatible(item, "string")))
    }

    fn secret(&self, item: &Item, path: &[&str]) -> Result<Secret, String> {
        let secret = match (item.as_str(), item.as_bool()) {
            (Some(value), _) => Ok(Secret::set(value)),
            (_, Some(kept)) => Secret::keep(kept),
            _ => Err(Secret::wrong_type(go_type(item))),
        };
        secret.map_err(|message| self.wrong(path, &message))
    }

    fn wrong(&self, path: &[&str], message: &str) -> String {
        let line = self.keys.iter().find(|key| key.path == path).map_or(1, |key| key.line);
        let path: Vec<String> = path.iter().map(|name| name.to_string()).collect();
        format!("toml: line {line} (last key {}): {message}", quote(&dotted(&path)))
    }
}

/// The items of a field, which Go finds in any case.
fn fields<'a>(table: &'a dyn TableLike, field: &'a str) -> impl Iterator<Item = (&'a str, &'a Item)> {
    table.iter().filter(move |(key, _)| names(key, field))
}

/// Adds every key under table that is written out, and where it is: a table by
/// its header, anything else by its name. A table that only a longer header or a
/// dotted key implies has neither.
fn list_keys(table: &dyn TableLike, path: &[String], out: &mut Vec<(usize, Vec<String>)>) {
    for (name, item) in table.iter() {
        let path: Vec<String> = path.iter().cloned().chain([name.to_string()]).collect();
        let at = table.key(name).and_then(|key| key.span()).map_or(0, |span| span.start);
        match item {
            Item::None => {}
            Item::Table(t) => {
                if !t.is_implicit() && !t.is_dotted() {
                    out.push((t.span().map_or(at, |span| span.start), path.clone()));
                }
                list_keys(t, &path, out);
            }
            Item::ArrayOfTables(tables) => {
                for t in tables {
                    out.push((t.span().map_or(at, |span| span.start), path.clone()));
                    list_keys(t, &path, out);
                }
            }
            Item::Value(value) => {
                if !value.as_inline_table().is_some_and(|t| t.is_dotted()) {
                    out.push((at, path.clone()));
                }
                list_value(value, &path, out);
            }
        }
    }
}

fn list_value(value: &Value, path: &[String], out: &mut Vec<(usize, Vec<String>)>) {
    match value {
        Value::InlineTable(t) => list_keys(t, path, out),
        Value::Array(values) => values.iter().for_each(|v| list_value(v, path, out)),
        _ => {}
    }
}

fn line(data: &[u8], at: usize) -> usize {
    1 + data[..at.min(data.len())].iter().filter(|b| **b == b'\n').count()
}

fn incompatible(item: &Item, want: &str) -> String {
    format!("incompatible types: TOML value has type {}; destination has type {want}", go_type(item))
}

/// The Go type BurntSushi/toml reads an item as.
fn go_type(item: &Item) -> &'static str {
    match item {
        Item::Value(Value::String(_)) => "string",
        Item::Value(Value::Integer(_)) => "int64",
        Item::Value(Value::Float(_)) => "float64",
        Item::Value(Value::Boolean(_)) => "bool",
        Item::Value(Value::Datetime(_)) => "time.Time",
        Item::Value(Value::Array(_)) => "[]interface {}",
        Item::ArrayOfTables(_) => "[]map[string]interface {}",
        Item::None | Item::Table(_) | Item::Value(Value::InlineTable(_)) => "map[string]interface {}",
    }
}

fn dotted(path: &[String]) -> String {
    path.iter().map(|name| key(name)).collect::<Vec<_>>().join(".")
}

/// A key as TOML spells it: bare when it can be.
pub fn key(name: &str) -> String {
    let bare = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if bare { name.into() } else { string(name) }
}

/// A TOML basic string.
pub fn string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0c' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c < ' ' || c == '\x7f' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
