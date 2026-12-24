//! The parts of Go's standard library whose output brout's callers see: quoted
//! strings, durations and JSON in Go's own words. The tests hold each one
//! against what Go printed (testdata/values.json and testdata/exchanges.json).

pub mod json;
mod printable;
pub mod proxy;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use printable::PRINTABLE;

/// Quotes s as fmt's %q does.
pub fn quote(s: &str) -> String {
    quote_bytes(s.as_bytes())
}

/// Quotes bytes that may not be UTF-8, as strconv.Quote does.
pub fn quote_bytes(bytes: &[u8]) -> String {
    let mut out = String::from("\"");
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\x07' => out.push_str("\\a"),
                '\x08' => out.push_str("\\b"),
                '\x0c' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\x0b' => out.push_str("\\v"),
                c if printable(c) => out.push(c),
                c if c < ' ' || c == '\x7f' => out.push_str(&format!("\\x{:02x}", c as u32)),
                c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push_str(&format!("\\U{:08x}", c as u32)),
            }
        }
        for b in chunk.invalid() {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out.push('"');
    out
}

/// strconv.IsPrint: letters, marks, numbers, punctuation, symbols and space.
fn printable(c: char) -> bool {
    let c = c as u32;
    let next = PRINTABLE.partition_point(|(from, _)| *from <= c);
    next > 0 && c <= PRINTABLE[next - 1].1
}

/// The text of bytes that may not be UTF-8: each wrong byte becomes U+FFFD, as
/// it does when Go encodes a string.
pub fn text(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(chunk.invalid().iter().map(|_| char::REPLACEMENT_CHARACTER));
    }
    out
}

const NANOSECOND: u64 = 1;
const MICROSECOND: u64 = 1_000;
const MILLISECOND: u64 = 1_000_000;
const SECOND: u64 = 1_000_000_000;

/// Prints nanoseconds as time.Duration.String does, such as "1m30s".
pub fn duration_string(nanos: i64) -> String {
    let sign = if nanos < 0 { "-" } else { "" };
    let n = nanos.unsigned_abs();
    if n == 0 {
        return "0s".into();
    }
    if n < SECOND {
        let (unit, name) = match n {
            _ if n < MICROSECOND => (NANOSECOND, "ns"),
            _ if n < MILLISECOND => (MICROSECOND, "µs"),
            _ => (MILLISECOND, "ms"),
        };
        return format!("{sign}{}{name}", decimal(n, unit));
    }
    let (minutes, rest) = (n / (60 * SECOND), n % (60 * SECOND));
    let seconds = decimal(rest, SECOND);
    match (minutes / 60, minutes % 60) {
        (0, 0) => format!("{sign}{seconds}s"),
        (0, m) => format!("{sign}{m}m{seconds}s"),
        (h, m) => format!("{sign}{h}h{m}m{seconds}s"),
    }
}

/// n / unit, for a unit that is a power of ten, with no trailing zeros.
fn decimal(n: u64, unit: u64) -> String {
    let digits = unit.ilog10() as usize;
    let fraction = format!("{:0digits$}", n % unit);
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() { (n / unit).to_string() } else { format!("{}.{fraction}", n / unit) }
}

/// Parses text such as "1h2m3.5s" into nanoseconds, as time.ParseDuration
/// does, with its error text.
pub fn parse_duration(text: &str) -> Result<i64, String> {
    let quote = |s: &str| {
        let byte = |b: u8| match b {
            b'"' | b'\\' => format!("\\{}", b as char),
            b' '..0x80 => (b as char).to_string(),
            _ => format!("\\x{b:02x}"), // package time does not know UTF-8
        };
        format!("\"{}\"", s.bytes().map(byte).collect::<String>())
    };
    let invalid = || format!("time: invalid duration {}", quote(text));
    let (negative, mut rest) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if rest == "0" {
        return Ok(0);
    }
    if rest.is_empty() {
        return Err(invalid());
    }
    let limit = 1u64 << 63;
    let mut total = 0u64;
    while !rest.is_empty() {
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        let (whole, after) = rest.split_at(end);
        let (fraction, after) = match after.strip_prefix('.') {
            Some(after) => after.split_at(after.find(|c: char| !c.is_ascii_digit()).unwrap_or(after.len())),
            None => ("", after),
        };
        if whole.is_empty() && fraction.is_empty() {
            return Err(invalid());
        }
        let value = if whole.is_empty() { Ok(0) } else { whole.parse::<u64>() };
        let value = value.ok().filter(|v| *v <= limit).ok_or_else(invalid)?;
        let (unit, after) = after.split_at(after.find(|c: char| c == '.' || c.is_ascii_digit()).unwrap_or(after.len()));
        let scale = match unit {
            "" => return Err(format!("time: missing unit in duration {}", quote(text))),
            "ns" => NANOSECOND,
            "us" | "µs" | "μs" => MICROSECOND,
            "ms" => MILLISECOND,
            "s" => SECOND,
            "m" => 60 * SECOND,
            "h" => 3600 * SECOND,
            _ => return Err(format!("time: unknown unit {} in duration {}", quote(unit), quote(text))),
        };
        let value = value.checked_mul(scale).filter(|v| *v <= limit).ok_or_else(invalid)?;
        // Digits past what fits do not change a count of nanoseconds.
        let (mut part, mut size) = (0u64, 1f64);
        for d in fraction.bytes() {
            match part.checked_mul(10).and_then(|p| p.checked_add(u64::from(d - b'0'))).filter(|p| *p < limit) {
                Some(p) => (part, size) = (p, size * 10.0),
                None => break,
            }
        }
        let value = value + (part as f64 * (scale as f64 / size)) as u64;
        total = total.checked_add(value).filter(|t| *t <= limit).ok_or_else(invalid)?;
        rest = after;
    }
    match (negative, i64::try_from(total)) {
        (true, _) => Ok((total as i64).wrapping_neg()), // limit itself is i64::MIN
        (false, Ok(total)) => Ok(total),
        (false, Err(_)) => Err(invalid()),
    }
}

/// http.CanonicalHeaderKey: X-Api-Key for x-api-key, and a name that is not a
/// header token as it is.
pub fn canonical_header(name: &str) -> String {
    let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    if !name.bytes().all(token) {
        return name.into();
    }
    let mut upper = true;
    name.chars()
        .map(|c| {
            let c = if upper { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() };
            upper = c == '-';
            c
        })
        .collect()
}

/// The text of a failed system call as Go's *fs.PathError prints it, such as
/// "open config.toml: no such file or directory".
pub fn path_error(op: &str, path: &std::path::Path, err: &std::io::Error) -> String {
    format!("{op} {}: {}", path.display(), os_error(err))
}

/// The text of a failed read of a whole file. A directory opens, and fails to
/// read.
pub fn read_error(path: &std::path::Path, err: &std::io::Error) -> String {
    let op = if err.kind() == std::io::ErrorKind::IsADirectory { "read" } else { "open" };
    path_error(op, path, err)
}

/// The system's own words for err, which Go starts with a small letter.
pub fn os_error(err: &std::io::Error) -> String {
    let text = err.to_string();
    let text = text.split(" (os error").next().unwrap_or_default();
    let mut chars = text.chars();
    match (err.raw_os_error(), chars.next()) {
        (Some(_), Some(first)) => first.to_lowercase().chain(chars).collect(),
        _ => text.into(),
    }
}

/// A moment in UTC, to the second and with its nanoseconds.
pub struct Utc {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub nanos: u32,
}

/// Splits a time after 1970 into its UTC calendar fields.
pub fn utc(at: SystemTime) -> Utc {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let (days, seconds) = ((since.as_secs() / 86400) as i64, (since.as_secs() % 86400) as u32);
    // Howard Hinnant's civil_from_days: years start in March, so a leap day is
    // the last day of its year.
    let days = days + 719_468;
    let (era, day_of_era) = (days / 146_097, days % 146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    Utc {
        year: year_of_era + era * 400 + i64::from(month <= 2),
        month: month as u32,
        day: (day_of_year - (153 * shifted + 2) / 5 + 1) as u32,
        hour: seconds / 3600,
        minute: seconds / 60 % 60,
        second: seconds % 60,
        nanos: since.subsec_nanos(),
    }
}
