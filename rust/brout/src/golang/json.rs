//! JSON as Go's encoding/json reads and writes it.
//!
//! brout's answers quote this package's error text, and it takes input that
//! serde_json does not: bytes that are not UTF-8, half a surrogate pair, a
//! field name in another case, and a key given twice.

use bytes::Bytes;

use super::{quote_bytes, text};

/// One JSON value as it was written, without the space around it. Empty is no
/// value.
pub type RawMessage = Bytes;

/// The deepest nesting Go reads.
const MAX_DEPTH: usize = 10_000;

/// Why bytes are not JSON.
#[derive(Debug, PartialEq)]
pub enum Syntax {
    /// The input ends before its first value does; blank says it holds only space.
    Ended { blank: bool },
    Invalid(String),
}

impl Syntax {
    /// The error of json.Unmarshal.
    pub fn unmarshal(self) -> String {
        match self {
            Syntax::Ended { .. } => "unexpected end of JSON input".into(),
            Syntax::Invalid(message) => message,
        }
    }

    /// The error of json.Decoder.Decode.
    pub fn decoder(self) -> String {
        match self {
            Syntax::Ended { blank: true } => "EOF".into(),
            Syntax::Ended { blank: false } => "unexpected EOF".into(),
            Syntax::Invalid(message) => message,
        }
    }
}

/// Reads data as one value and nothing after it, as json.Unmarshal does.
pub fn unmarshal(data: &[u8]) -> Result<Value<'_>, String> {
    let (value, rest) = decode(data).map_err(Syntax::unmarshal)?;
    match rest.first() {
        None => Ok(value),
        Some(_) => Err(invalid_character(rest, "after top-level value")),
    }
}

/// Reads the first value of data, as json.Decoder.Decode does, and returns
/// what follows it and the space after it.
pub fn decode(data: &[u8]) -> Result<(Value<'_>, &[u8]), Syntax> {
    let start = space(data, 0);
    if start == data.len() {
        return Err(Syntax::Ended { blank: true });
    }
    let end = check(data, start)?;
    Ok((Value(&data[start..end]), &data[space(data, end)..]))
}

fn space(data: &[u8], mut at: usize) -> usize {
    while matches!(data.get(at), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        at += 1;
    }
    at
}

fn invalid(data: &[u8], context: &str) -> Syntax {
    Syntax::Invalid(invalid_character(data, context))
}

/// Names the character data starts with.
fn invalid_character(data: &[u8], context: &str) -> String {
    let chunk = data[..data.len().min(4)].utf8_chunks().next();
    let first = chunk.and_then(|c| c.valid().chars().next());
    let shown = match first {
        Some('\'') => r"'\''".into(),
        Some('"') => "'\"'".into(),
        _ => {
            let quoted = quote_bytes(&data[..first.map_or(1, char::len_utf8)]);
            format!("'{}'", &quoted[1..quoted.len() - 1])
        }
    };
    format!("invalid character {shown} {context}")
}

const ENDED: Syntax = Syntax::Ended { blank: false };

/// What the scan expects next.
enum Expect {
    Value,
    /// A value, or the end of the array that just started.
    FirstElement,
    Key,
    /// A key, or the end of the object that just started.
    FirstKey,
    /// The end of the innermost container, or a comma and more of it.
    More,
}

/// Checks the value that starts at data[at] and returns where it ends. It
/// keeps its own stack, so deep nesting costs no stack space.
fn check(data: &[u8], mut at: usize) -> Result<usize, Syntax> {
    let mut objects: Vec<bool> = Vec::new(); // the open containers: true for an object
    let mut expect = Expect::Value;
    loop {
        at = space(data, at);
        let c = *data.get(at).ok_or(ENDED)?;
        match (&expect, c) {
            (Expect::FirstElement, b']') | (Expect::FirstKey, b'}') => {
                objects.pop();
                at += 1;
                expect = Expect::More;
            }
            (Expect::Key | Expect::FirstKey, _) => {
                if c != b'"' {
                    return Err(invalid(&data[at..], "looking for beginning of object key string"));
                }
                at = space(data, check_string(data, at)?);
                if *data.get(at).ok_or(ENDED)? != b':' {
                    return Err(invalid(&data[at..], "after object key"));
                }
                at += 1;
                expect = Expect::Value;
            }
            (Expect::Value | Expect::FirstElement, b'{' | b'[') => {
                if objects.len() == MAX_DEPTH {
                    return Err(Syntax::Invalid("exceeded max depth".into()));
                }
                objects.push(c == b'{');
                at += 1;
                expect = if c == b'{' { Expect::FirstKey } else { Expect::FirstElement };
            }
            (Expect::Value | Expect::FirstElement, _) => {
                at = match c {
                    b'"' => check_string(data, at)?,
                    b'-' | b'0'..=b'9' => check_number(data, at)?,
                    b'n' => check_literal(data, at, "null")?,
                    b't' => check_literal(data, at, "true")?,
                    b'f' => check_literal(data, at, "false")?,
                    _ => return Err(invalid(&data[at..], "looking for beginning of value")),
                };
                expect = Expect::More;
            }
            (Expect::More, _) => {
                let object = *objects.last().expect("More is expected only inside a container");
                match (object, c) {
                    (true, b',') => expect = Expect::Key,
                    (false, b',') => expect = Expect::Value,
                    (true, b'}') | (false, b']') => {
                        objects.pop();
                    }
                    (true, _) => return Err(invalid(&data[at..], "after object key:value pair")),
                    (false, _) => return Err(invalid(&data[at..], "after array element")),
                }
                at += 1;
            }
        }
        if objects.is_empty() {
            return Ok(at);
        }
    }
}

fn check_literal(data: &[u8], at: usize, literal: &str) -> Result<usize, Syntax> {
    for (i, want) in literal.bytes().enumerate() {
        match data.get(at + i) {
            None => return Err(ENDED),
            Some(c) if *c != want => {
                let context = format!("in literal {literal} (expecting '{}')", want as char);
                return Err(invalid(&data[at + i..], &context));
            }
            Some(_) => {}
        }
    }
    Ok(at + literal.len())
}

fn check_number(data: &[u8], mut at: usize) -> Result<usize, Syntax> {
    // One digit or more, or an error that names what stands there.
    let digits = |mut at: usize| match data.get(at) {
        None => Err(ENDED),
        Some(b'0'..=b'9') => {
            while matches!(data.get(at), Some(b'0'..=b'9')) {
                at += 1;
            }
            Ok(at)
        }
        Some(_) => Err(invalid(&data[at..], "in numeric literal")),
    };
    if data[at] == b'-' {
        at += 1;
    }
    at = if data.get(at) == Some(&b'0') { at + 1 } else { digits(at)? };
    if data.get(at) == Some(&b'.') {
        at = digits(at + 1)?;
    }
    if matches!(data.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(data.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        at = digits(at)?;
    }
    Ok(at)
}

fn check_string(data: &[u8], mut at: usize) -> Result<usize, Syntax> {
    at += 1;
    loop {
        match *data.get(at).ok_or(ENDED)? {
            b'"' => return Ok(at + 1),
            b'\\' => {
                let c = *data.get(at + 1).ok_or(ENDED)?;
                let length = if c == b'u' { 6 } else { 2 };
                let escape = &data[at..data.len().min(at + length)];
                let good = match c {
                    b'u' => escape[2..].iter().all(u8::is_ascii_hexdigit),
                    _ => b"\"\\/bfnrt".contains(&c),
                };
                if !good {
                    return Err(Syntax::Invalid(format!("invalid escape sequence {} in string", show_escape(escape))));
                }
                if escape.len() < length {
                    return Err(ENDED);
                }
                at += length;
            }
            0..b' ' => return Err(invalid(&data[at..], "in string")),
            _ => at += 1,
        }
    }
}

/// An escape sequence between backquotes, or quoted when it would not show.
fn show_escape(escape: &[u8]) -> String {
    match std::str::from_utf8(escape) {
        Ok(s) if s.chars().all(|c| c != '`' && !c.is_whitespace() && super::printable(c)) => format!("`{s}`"),
        _ => quote_bytes(escape),
    }
}

/// The type of a JSON value, by the name Go's errors use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Null,
    Bool,
    Number,
    String,
    Array,
    Object,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Null => "null",
            Kind::Bool => "bool",
            Kind::Number => "number",
            Kind::String => "string",
            Kind::Array => "array",
            Kind::Object => "object",
        }
    }
}

/// One value that has been checked, without the space around it.
#[derive(Clone, Copy, Debug)]
pub struct Value<'a>(&'a [u8]);

impl<'a> Value<'a> {
    pub fn raw(self) -> &'a [u8] {
        self.0
    }

    /// The value as part of data, the message it was read from, with no copy.
    pub fn message(self, data: &Bytes) -> RawMessage {
        data.slice_ref(self.0)
    }

    pub fn kind(self) -> Kind {
        match self.0[0] {
            b'n' => Kind::Null,
            b't' | b'f' => Kind::Bool,
            b'"' => Kind::String,
            b'[' => Kind::Array,
            b'{' => Kind::Object,
            _ => Kind::Number,
        }
    }

    /// The text of a string, and None for any other value.
    pub fn string(self) -> Option<String> {
        (self.kind() == Kind::String).then(|| unescape(self.0))
    }

    /// The members of an object in their order. A key can come twice.
    pub fn members(self) -> impl Iterator<Item = (String, Value<'a>)> {
        let mut parts = Parts { data: self.0, at: 1, open: self.kind() == Kind::Object };
        std::iter::from_fn(move || {
            let key = parts.next()?;
            let value = parts.next()?;
            Some((unescape(key.0), value))
        })
    }

    /// The elements of an array.
    pub fn elements(self) -> impl Iterator<Item = Value<'a>> {
        Parts { data: self.0, at: 1, open: self.kind() == Kind::Array }
    }
}

/// The values inside a checked container; an object's keys are among them.
struct Parts<'a> {
    data: &'a [u8],
    at: usize,
    open: bool,
}

impl<'a> Iterator for Parts<'a> {
    type Item = Value<'a>;

    fn next(&mut self) -> Option<Value<'a>> {
        if !self.open {
            return None;
        }
        while matches!(self.data[self.at], b' ' | b'\t' | b'\r' | b'\n' | b',' | b':') {
            self.at += 1;
        }
        let start = self.at;
        if matches!(self.data[start], b']' | b'}') {
            self.open = false;
            return None;
        }
        self.at = skip(self.data, start);
        Some(Value(&self.data[start..self.at]))
    }
}

/// Where the checked value that starts at data[at] ends.
fn skip(data: &[u8], mut at: usize) -> usize {
    let mut depth = 0;
    loop {
        match data[at] {
            b'"' => {
                at += 1;
                while data[at] != b'"' {
                    at += if data[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
            }
            b'{' | b'[' => {
                depth += 1;
                at += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                at += 1;
            }
            _ if depth > 0 => at += 1,
            _ => {
                while data.get(at).is_some_and(|c| c.is_ascii_alphanumeric() || b"+-.".contains(c)) {
                    at += 1;
                }
            }
        }
        if depth == 0 {
            return at;
        }
    }
}

/// The text of a checked string. Half a surrogate pair and a byte that is not
/// UTF-8 each become U+FFFD.
fn unescape(quoted: &[u8]) -> String {
    let body = &quoted[1..quoted.len() - 1];
    if !body.contains(&b'\\') {
        return text(body);
    }
    let unit = |at: usize| {
        let digits = body.get(at..at + 6).filter(|e| e.starts_with(b"\\u"))?;
        u32::from_str_radix(std::str::from_utf8(&digits[2..]).ok()?, 16).ok()
    };
    let mut out = Vec::with_capacity(body.len());
    let mut at = 0;
    while at < body.len() {
        if body[at] != b'\\' {
            out.push(body[at]);
            at += 1;
            continue;
        }
        let c = match body[at + 1] {
            b'u' => {
                let high = unit(at).unwrap_or_default();
                at += 4;
                let c = match (high, unit(at + 2)) {
                    (0xd800..0xdc00, Some(low @ 0xdc00..0xe000)) => {
                        at += 6;
                        char::from_u32(0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00))
                    }
                    _ => char::from_u32(high),
                };
                c.unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            b'b' => '\x08',
            b'f' => '\x0c',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            c => c as char,
        };
        at += 2;
        out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    }
    text(&out)
}

/// Where a value sits in what is being decoded, for the error that names it.
pub enum Path<'p> {
    /// The Go type decoded into, such as decision.Response.
    Root(&'p str),
    In(&'p Path<'p>, String),
}

impl Path<'_> {
    pub fn child(&self, name: impl ToString) -> Path<'_> {
        Path::In(self, name.to_string().replace('~', "~0").replace('/', "~1"))
    }

    /// The error for a value that does not fit go_type. shown is the value for
    /// a number that is out of range, or empty.
    fn mismatch(&self, value: Value<'_>, shown: bool, go_type: &str) -> String {
        let mut found = value.kind().name().to_string();
        if shown {
            found = format!("{found} {}", text(value.0));
        }
        let mut names = Vec::new();
        let mut at = self;
        let root = loop {
            match at {
                Path::Root(root) => break root.rsplit('.').next().unwrap_or_default(),
                Path::In(parent, name) => {
                    names.push(name.as_str());
                    at = parent;
                }
            }
        };
        let place = match names.first() {
            None => "Go value".into(),
            Some(last) => {
                let field = if last.bytes().all(|b| b.is_ascii_digit()) { "" } else { "Go struct field " };
                names.push(root);
                names.reverse();
                format!("{field}{}", names.join("."))
            }
        };
        format!("json: cannot unmarshal {found} into {place} of type {go_type}")
    }
}

/// Reports whether a key names the field: Go takes a field in any case.
pub fn names(key: &str, field: &str) -> bool {
    let fold = |c: char| match c {
        '\u{17f}' => 's', // the long s and the kelvin sign fold to ASCII
        '\u{212a}' => 'k',
        c => c.to_ascii_lowercase(),
    };
    key.chars().map(fold).eq(field.chars())
}

/// Decodes a value into a Go struct or map: each member goes to member, with
/// its path. null does nothing, and returns false.
pub fn members<'a>(value: Value<'a>, path: &Path<'_>, go_type: &str, mut member: impl FnMut(String, Value<'a>, &Path<'_>) -> Result<(), String>) -> Result<bool, String> {
    match value.kind() {
        Kind::Null => Ok(false),
        Kind::Object => {
            for (key, value) in value.members() {
                let path = path.child(&key);
                member(key, value, &path)?;
            }
            Ok(true)
        }
        _ => Err(path.mismatch(value, false, go_type)),
    }
}

/// Decodes a value into a Go slice. Go writes over the elements a slice
/// already has, so a key given twice merges them; null empties it.
pub fn elements<T: Default>(value: Value<'_>, path: &Path<'_>, go_type: &str, into: &mut Vec<T>, mut element: impl FnMut(Value<'_>, &Path<'_>, &mut T) -> Result<(), String>) -> Result<(), String> {
    match value.kind() {
        Kind::Null => into.clear(),
        Kind::Array => {
            let mut length = 0;
            for (i, value) in value.elements().enumerate() {
                if i == into.len() {
                    into.push(T::default());
                }
                element(value, &path.child(i), &mut into[i])?;
                length = i + 1;
            }
            into.truncate(length);
        }
        _ => return Err(path.mismatch(value, false, go_type)),
    }
    Ok(())
}

/// Decodes a string; null leaves into as it is.
pub fn string(value: Value<'_>, path: &Path<'_>, go_type: &str, into: &mut String) -> Result<(), String> {
    match value.kind() {
        Kind::Null => {}
        Kind::String => *into = unescape(value.0),
        _ => return Err(path.mismatch(value, false, go_type)),
    }
    Ok(())
}

/// Decodes a *string; null is None.
pub fn optional_string(value: Value<'_>, path: &Path<'_>) -> Result<Option<String>, String> {
    match value.kind() {
        Kind::Null => Ok(None),
        _ => {
            let mut s = String::new();
            string(value, path, "string", &mut s).map(|()| Some(s))
        }
    }
}

/// Decodes a *float64; null is None.
pub fn float(value: Value<'_>, path: &Path<'_>) -> Result<Option<f64>, String> {
    match value.kind() {
        Kind::Null => Ok(None),
        Kind::Number => {
            let parsed = std::str::from_utf8(value.0).ok().and_then(|s| s.parse::<f64>().ok());
            parsed.filter(|f| f.is_finite()).map(Some).ok_or_else(|| path.mismatch(value, true, "float64"))
        }
        _ => Err(path.mismatch(value, false, "float64")),
    }
}

/// Decodes an int; null leaves into as it is.
pub fn int(value: Value<'_>, path: &Path<'_>, into: &mut i64) -> Result<(), String> {
    match value.kind() {
        Kind::Null => {}
        Kind::Number => {
            let parsed = std::str::from_utf8(value.0).ok().and_then(|s| s.parse().ok());
            *into = parsed.ok_or_else(|| path.mismatch(value, true, "int"))?;
        }
        _ => return Err(path.mismatch(value, false, "int")),
    }
    Ok(())
}

/// The error of a value that does not fit go_type, with a reason after it.
pub fn mismatch(value: Value<'_>, path: &Path<'_>, go_type: &str) -> String {
    path.mismatch(value, false, go_type)
}

/// A value that writes itself as JSON.
pub trait Encode {
    fn encode(&self, w: &mut Writer);
}

/// Writes JSON as Go does: no space, and object members in the order given.
pub struct Writer {
    out: Vec<u8>,
    html: bool,
    comma: bool, // the next key or element needs one before it
}

/// json.Marshal, which also escapes &, < and >.
pub fn marshal(v: &impl Encode) -> Vec<u8> {
    write(v, true)
}

/// json.Encoder with SetEscapeHTML(false), and no newline at the end.
pub fn encode(v: &impl Encode) -> Vec<u8> {
    write(v, false)
}

fn write(v: &impl Encode, html: bool) -> Vec<u8> {
    let mut w = Writer { out: Vec::new(), html, comma: false };
    v.encode(&mut w);
    w.out
}

impl Writer {
    fn separate(&mut self) {
        if std::mem::replace(&mut self.comma, true) {
            self.out.push(b',');
        }
    }

    fn nested(&mut self, open: u8, close: u8, inside: impl FnOnce(&mut Self)) {
        self.separate();
        self.out.push(open);
        self.comma = false;
        inside(self);
        self.out.push(close);
        self.comma = true;
    }

    pub fn object(&mut self, members: impl FnOnce(&mut Self)) {
        self.nested(b'{', b'}', members);
    }

    pub fn array(&mut self, elements: impl FnOnce(&mut Self)) {
        self.nested(b'[', b']', elements);
    }

    /// Writes a member's name; its value comes next.
    pub fn key(&mut self, name: &str) -> &mut Self {
        self.string(name);
        self.out.push(b':');
        self.comma = false;
        self
    }

    pub fn string(&mut self, s: &str) {
        self.separate();
        self.quoted(s, self.html);
    }

    /// Writes a string with &, < and > escaped, whatever the writer does.
    pub fn html_string(&mut self, s: &str) {
        self.separate();
        self.quoted(s, true);
    }

    fn quoted(&mut self, s: &str, html: bool) {
        self.out.push(b'"');
        for c in s.chars() {
            match c {
                '"' => self.out.extend(b"\\\""),
                '\\' => self.out.extend(b"\\\\"),
                '\x08' => self.out.extend(b"\\b"),
                '\x0c' => self.out.extend(b"\\f"),
                '\n' => self.out.extend(b"\\n"),
                '\r' => self.out.extend(b"\\r"),
                '\t' => self.out.extend(b"\\t"),
                c if c < ' ' || escaped(c, html) => self.out.extend(format!("\\u{:04x}", c as u32).bytes()),
                c => self.out.extend(c.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
        self.out.push(b'"');
    }

    pub fn bool(&mut self, b: bool) {
        self.separate();
        self.out.extend(b.to_string().bytes());
    }

    pub fn null(&mut self) {
        self.separate();
        self.out.extend(b"null");
    }

    pub fn int(&mut self, n: i64) {
        self.separate();
        self.out.extend(n.to_string().bytes());
    }

    /// Writes the shortest digits that read back as f, with an exponent for
    /// what is under 1e-6 or from 1e21.
    pub fn float(&mut self, f: f64) {
        self.separate();
        let size = f.abs();
        let s = if size != 0.0 && !(1e-6..1e21).contains(&size) {
            let s = format!("{f:e}");
            if s.contains("e-") { s } else { s.replace('e', "e+") }
        } else {
            f.to_string()
        };
        self.out.extend(s.bytes());
    }

    /// Writes a checked value without the space in it. An empty message, as a
    /// nil json.RawMessage, is null.
    pub fn raw(&mut self, raw: &RawMessage) {
        if raw.is_empty() {
            return self.null();
        }
        self.separate();
        compact(raw, Some(self.html), &mut self.out);
    }
}

fn escaped(c: char, html: bool) -> bool {
    matches!(c, '\u{2028}' | '\u{2029}') || html && matches!(c, '<' | '>' | '&')
}

/// The text of a value without the space in it, as json.Compact makes it.
pub fn compacted(value: Value<'_>) -> String {
    let mut out = Vec::new();
    compact(value.0, None, &mut out);
    text(&out)
}

/// The text of a value over several lines, as json.Indent makes it with two
/// spaces a level.
pub fn indented(value: Value<'_>) -> String {
    fn line(out: &mut String, depth: usize) {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    }
    let compact = compacted(value);
    let (mut out, mut depth, mut string, mut escaped, mut opened) = (String::new(), 0, false, false, false);
    for c in compact.chars() {
        if string {
            out.push(c);
            string = escaped || c != '"';
            escaped = !escaped && c == '\\';
            continue;
        }
        let empty = std::mem::replace(&mut opened, matches!(c, '{' | '[')) && matches!(c, '}' | ']');
        if out.ends_with(['{', '[']) && !empty && depth > 0 {
            line(&mut out, depth);
        }
        match c {
            '{' | '[' => {
                depth += 1;
                out.push(c);
            }
            '}' | ']' => {
                depth -= 1;
                if !empty {
                    line(&mut out, depth);
                }
                out.push(c);
            }
            ',' => {
                out.push(c);
                line(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c => {
                string = c == '"';
                out.push(c);
            }
        }
    }
    out
}

/// Copies a checked value without the space in it. html is None to keep every
/// string as it is, or whether to escape &, < and > beside the two line
/// separators that JavaScript does not take.
fn compact(raw: &[u8], html: Option<bool>, out: &mut Vec<u8>) {
    let mut string = false;
    let mut at = 0;
    while at < raw.len() {
        let c = raw[at];
        match c {
            b' ' | b'\t' | b'\r' | b'\n' if !string => {}
            b'\\' => {
                out.extend(&raw[at..at + 2]);
                at += 1;
            }
            b'<' | b'>' | b'&' if html == Some(true) => out.extend(format!("\\u{c:04x}").bytes()),
            0xe2 if html.is_some() && matches!(raw.get(at..at + 3), Some([_, 0x80, 0xa8 | 0xa9])) => {
                out.extend(format!("\\u20{:02x}", raw[at + 2] - 0x80).bytes());
                at += 2;
            }
            _ => {
                string ^= c == b'"';
                out.push(c);
            }
        }
        at += 1;
    }
}
