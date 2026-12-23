//! Writes and reads brout's request log: one JSONL file per UTC day,
//! YYYY-MM-DD.jsonl, with one entry per request (D5). Only brout serve writes it
//! (D10).

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use brout::BoxFuture;
use brout::golang::json::{self, Encode, Path as At, Value, Writer as Json, encode};
use brout::golang::{path_error, quote, read_error, text, utc};
use brout::server::Exchange;
use bytes::Bytes;

/// The entry version this brout writes. A later brout must read every version it
/// ever wrote.
const VERSION: i64 = 1;

/// One log line, as the readers need it.
#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub id: String,
    /// When the request started, such as 2026-10-25 15:30:12, in UTC.
    pub time: String,
    pub duration_ms: i64,
    /// None when the body did not parse.
    pub requested_model: Option<String>,
    /// None when nothing answered.
    pub model: Option<String>,
    pub status: i64,
    pub replay_of: Option<String>,
    /// The decompressed body; a string when it is not JSON.
    pub request: Bytes,
    /// The body brout answered with.
    pub response: Bytes,
    /// The line as read from the file.
    pub raw: Bytes,
}

/// Takes one line of text for a person, without its newline.
pub type Warn = dyn Fn(&str) + Send + Sync;

/// Appends entries to the files in one directory. brout serve holds one.
pub struct Writer {
    dir: PathBuf,
    warn: Box<Warn>,
    /// Held by a blocking thread while it writes one line, never by a task that
    /// waits.
    writing: Mutex<()>,
}

impl Writer {
    pub fn new(dir: PathBuf, warn: Box<Warn>) -> Arc<Writer> {
        Arc::new(Writer { dir, warn, writing: Mutex::new(()) })
    }

    /// Writes one exchange. It is [`brout::server::Options::finish`], so the caller
    /// has its answer only after the entry is in the file. A failure goes to warn
    /// and does not fail the request.
    pub fn finish(self: &Arc<Self>, exchange: Exchange) -> BoxFuture<'static, ()> {
        let writer = self.clone();
        Box::pin(async move {
            let id = exchange.id.clone();
            let work = writer.clone();
            let written = tokio::task::spawn_blocking(move || work.append(&exchange)).await;
            if let Err(err) = written.unwrap_or_else(|err| Err(err.to_string())) {
                (writer.warn)(&format!("{id} request log: {err}"));
            }
        })
    }

    /// Writes the exchange as one line, with one write call, to the file of its
    /// day.
    fn append(&self, exchange: &Exchange) -> Result<(), String> {
        let path = file_of(&self.dir, &exchange.id)?;
        let mut line = encode(&Line(exchange));
        // A body nested to JSON's limit is too deep inside an entry, and no reader
        // could read that line.
        json::unmarshal(&line).map_err(|err| format!("encoding the entry: json: error calling MarshalJSON for type *jsontext.Value: {err}"))?;
        line.push(b'\n');

        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        make_dir(&self.dir)?;
        let open = OpenOptions::new().read(true).append(true).create(true).mode(0o600).open(&path);
        let mut file = open.map_err(|err| path_error("open", &path, &err))?;
        if ends_torn(&mut file).map_err(|err| path_error("read", &path, &err))? {
            // A crash or a failed write left a line without its newline. End it, so
            // this entry gets a line of its own and readers skip only the fragment.
            line.insert(0, b'\n');
        }
        file.write_all(&line).map_err(|err| path_error("write", &path, &err))
    }
}

fn make_dir(dir: &Path) -> Result<(), String> {
    match DirBuilder::new().recursive(true).mode(0o700).create(dir) {
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Err(format!("mkdir {}: not a directory", dir.display())),
        made => made.map_err(|err| path_error("mkdir", dir, &err)),
    }
}

/// Reports whether file is not empty and does not end in a newline.
fn ends_torn(file: &mut File) -> io::Result<bool> {
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    let mut last = [0];
    file.seek(SeekFrom::End(-1))?;
    file.read_exact(&mut last)?;
    Ok(last != *b"\n")
}

/// The line of an exchange.
struct Line<'a>(&'a Exchange);

impl Encode for Line<'_> {
    fn encode(&self, w: &mut Json) {
        let ex = self.0;
        let nullable = |w: &mut Json, s: &str| if s.is_empty() { w.null() } else { w.string(s) };
        w.object(|w| {
            w.key("v").int(VERSION);
            w.key("id").string(&ex.id);
            w.key("time").string(&time_of(ex));
            w.key("duration_ms").int(ex.duration.as_millis() as i64);
            nullable(w.key("requested_model"), &ex.requested_model);
            nullable(w.key("model"), &ex.model);
            w.key("status").int(ex.status.into());
            w.key("attempts").array(|w| {
                for a in &ex.attempts {
                    w.object(|w| {
                        w.key("model").string(&a.model);
                        w.key("status").int(a.status.into());
                        if !a.error.is_empty() {
                            w.key("error").string(&a.error);
                        }
                        w.key("duration_ms").int(a.duration.as_millis() as i64);
                    });
                }
            });
            nullable(w.key("replay_of"), &ex.replay_of);
            let w = w.key("request");
            match &ex.request {
                None => w.null(),
                Some(body) if json::unmarshal(body).is_ok() => w.raw(body),
                Some(body) => w.html_string(&text(body)),
            }
            w.key("response").raw(&ex.response);
        });
    }
}

/// The start of an exchange as RFC 3339, to the millisecond and with no trailing
/// zeros.
fn time_of(ex: &Exchange) -> String {
    let at = utc(ex.start);
    let millis = format!(".{:03}", at.nanos / 1_000_000);
    let fraction = millis.trim_end_matches('0').trim_end_matches('.');
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}Z", at.year, at.month, at.day, at.hour, at.minute, at.second)
}

/// Names the file that holds the entry with id. An id starts with its UTC day, so
/// writer and readers agree on one file per id.
fn file_of(dir: &Path, id: &str) -> Result<PathBuf, String> {
    match id.get(..8).filter(|day| is_day(day)) {
        Some(day) => Ok(dir.join(format!("{}-{}-{}.jsonl", &day[..4], &day[4..6], &day[6..]))),
        None => Err(format!("{} is not a brout request id, such as 20261025-153012-7f3a9c", quote(id))),
    }
}

/// Whether text is a day of the calendar, as YYYYMMDD.
fn is_day(text: &str) -> bool {
    if text.len() != 8 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let number = |part: &str| part.parse::<u32>().unwrap_or_default();
    let (year, month, day) = (number(&text[..4]), number(&text[4..6]), number(&text[6..]));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => 0,
    };
    (1..=days).contains(&day)
}

/// Returns the entry with id. It reads the id's file up to that entry, and skips
/// lines it cannot read with a note to warn.
pub fn find(dir: &Path, id: &str, warn: &Warn) -> Result<Entry, String> {
    let path = file_of(dir, id)?;
    let mut found = None;
    let read = scan(&path, warn, |entry| {
        if entry.id == id {
            found = Some(entry);
        }
        found.is_none()
    });
    match read {
        Err(err) if err.kind() == ErrorKind::NotFound => Err(format!("no request {id}: {} does not exist", path.display())),
        Err(err) => Err(read_error(&path, &err)),
        Ok(()) => found.ok_or_else(|| format!("no request {id} in {}", path.display())),
    }
}

/// Returns up to n entries, newest first. It holds at most n entries while it
/// reads, and skips lines it cannot read with a note to warn.
pub fn latest(dir: &Path, n: usize, warn: &Warn) -> Result<Vec<Entry>, String> {
    // A directory that is not there, or not readable, has no entries.
    let names = std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|entry| entry.file_name().into_string().ok());
    let mut days: Vec<String> = names.filter(|name| is_day_file(name)).collect();
    days.sort();
    let mut out = Vec::new();
    for day in days.iter().rev() {
        // The newest entries of a file are its last lines: keep the last want of
        // them, oldest first.
        let want = n - out.len();
        if want == 0 {
            break;
        }
        let path = dir.join(day);
        let mut last = std::collections::VecDeque::new();
        let read = scan(&path, warn, |entry| {
            if last.len() == want {
                last.pop_front();
            }
            last.push_back(entry);
            true
        });
        read.map_err(|err| read_error(&path, &err))?;
        out.extend(last.into_iter().rev());
    }
    Ok(out)
}

/// Whether name looks like 2026-10-25.jsonl.
fn is_day_file(name: &str) -> bool {
    let Some(day) = name.strip_suffix(".jsonl") else { return false };
    day.len() == 10 && day.bytes().enumerate().all(|(i, b)| if matches!(i, 4 | 7) { b == b'-' } else { b.is_ascii_digit() })
}

/// Calls each with every entry in the file at path, in order, until it returns
/// false. A torn line, such as a crash leaves, or an entry of a version this brout
/// does not read is skipped with a note to warn, so one bad line does not hide the
/// rest of the day.
fn scan(path: &Path, warn: &Warn, mut each: impl FnMut(Entry) -> bool) -> io::Result<()> {
    let mut file = BufReader::new(File::open(path)?);
    for n in 1.. {
        let mut line = Vec::new(); // with no limit; a line holds a body of up to 64 MiB
        if file.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let line = Bytes::from(line);
        let line = line.slice_ref(line.trim_ascii());
        if line.is_empty() {
            continue;
        }
        match decode(line) {
            Err(why) => warn(&format!("{}:{n}: skipped: {why}", path.display())),
            Ok(entry) => {
                if !each(entry) {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Reads one line, checking its version before the rest. The error says why it
/// could not.
fn decode(line: Bytes) -> Result<Entry, String> {
    let not_an_entry = |err: String| format!("not a log entry: {err}");
    let value = json::unmarshal(&line).map_err(not_an_entry)?;
    let mut version = 0;
    json::members(value, &At::Root(""), "struct { V int }", |key, value, path| if json::names(&key, "v") { json::int(value, path, &mut version) } else { Ok(()) }).map_err(not_an_entry)?;
    if version != VERSION {
        return Err(format!("entry version {version}; this brout reads version {VERSION}"));
    }
    let entry = decode_entry(value, &line).map_err(|err| format!("not a version {VERSION} entry: {err}"))?;
    Ok(Entry { raw: line, ..entry })
}

fn decode_entry(value: Value<'_>, line: &Bytes) -> Result<Entry, String> {
    let mut e = Entry { time: "0001-01-01 00:00:00".into(), ..Entry::default() };
    json::members(value, &At::Root("requestlog.Entry"), "requestlog.Entry", |key, value, path| {
        match key.as_str() {
            k if json::names(k, "id") => json::string(value, path, "string", &mut e.id)?,
            k if json::names(k, "time") => {
                if let Some(time) = json::optional_string(value, path)? {
                    e.time = read_time(&time).ok_or_else(|| format!("{} is not a time in UTC, such as 2026-10-25T15:30:12Z", quote(&time)))?;
                }
            }
            k if json::names(k, "duration_ms") => json::int(value, path, &mut e.duration_ms)?,
            k if json::names(k, "requested_model") => e.requested_model = json::optional_string(value, path)?,
            k if json::names(k, "model") => e.model = json::optional_string(value, path)?,
            k if json::names(k, "status") => json::int(value, path, &mut e.status)?,
            k if json::names(k, "replay_of") => e.replay_of = json::optional_string(value, path)?,
            k if json::names(k, "request") => e.request = value.message(line),
            k if json::names(k, "response") => e.response = value.message(line),
            _ => {}
        }
        Ok(())
    })?;
    Ok(e)
}

/// The day and time of an RFC 3339 time in UTC, the only kind brout writes.
fn read_time(time: &str) -> Option<String> {
    let (day, clock) = time.strip_suffix('Z')?.split_once('T')?;
    let (clock, fraction) = clock.split_once('.').unwrap_or((clock, "0"));
    let two = |part: &str, limit: u32| part.len() == 2 && part.parse::<u32>().is_ok_and(|n| n < limit);
    let mut parts = clock.split(':');
    let good = two(parts.next()?, 24) && two(parts.next()?, 60) && two(parts.next()?, 60) && parts.next().is_none();
    let good = good && !fraction.is_empty() && fraction.bytes().all(|b| b.is_ascii_digit());
    let good = good && is_day_file(&format!("{day}.jsonl")) && is_day(&day.replace('-', ""));
    good.then(|| format!("{day} {clock}"))
}
