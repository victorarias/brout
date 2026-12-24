//! Reads a request body, decompressing gzip and zstd (F4).

use std::io::{self, Read};

use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt;

use crate::decision::Error;
use crate::golang::quote;

/// A tripwire on the request body, before and after decompression (F7):
/// TypeSafe, the largest any provider documents, accepts 32 MiB.
pub const BODY_LIMIT: usize = 64 << 20;

/// The largest zstd window brout allocates, as Go's decoder allows: 512 MiB. A
/// window takes memory only as the body fills it, and BODY_LIMIT ends that first.
const ZSTD_WINDOW_LOG: u32 = 29;

/// Reads body whole. encoding is the request's Content-Encoding header.
pub async fn read<B>(mut body: B, encoding: &str) -> Result<Bytes, Error>
where
    B: http_body::Body<Data = Bytes, Error: std::fmt::Display> + Unpin,
{
    let coding = encoding.trim().to_lowercase();
    let decompress = match coding.as_str() {
        "" | "identity" => None,
        "gzip" | "x-gzip" => Some(gzip as fn(&[u8]) -> io::Result<Vec<u8>>),
        "zstd" => Some(zstd as _),
        _ => {
            let message = format!("Content-Encoding {} is not supported; brout accepts gzip, x-gzip and zstd", quote(&coding));
            return Err(Error::new(415, "invalid_request", message));
        }
    };
    let invalid = |err: String| {
        // Go names the encoding as the caller wrote it once it has read a header.
        let shown = if matches!(err.as_str(), "EOF" | "gzip: invalid header") { &coding } else { encoding };
        Error::new(422, "invalid_request", format!("the body is not valid {shown}: {err}"))
    };

    let mut data = BytesMut::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|err| match encoding {
            "" => Error::new(400, "invalid_request", format!("reading the body: {err}")),
            _ => invalid(err.to_string()),
        })?;
        if let Ok(chunk) = frame.into_data() {
            data.extend_from_slice(&chunk);
            check_size(data.len())?;
        }
    }
    let Some(decompress) = decompress else { return Ok(data.freeze()) };
    // A small body can take tens of milliseconds to become a large one.
    let out = match tokio::task::spawn_blocking(move || decompress(&data)).await {
        Ok(out) => out.map_err(|err| invalid(reason(&err)))?,
        Err(err) => return Err(invalid(format!("the decompression stopped: {err}"))),
    };
    check_size(out.len())?;
    Ok(out.into())
}

fn check_size(size: usize) -> Result<(), Error> {
    if size <= BODY_LIMIT {
        return Ok(());
    }
    let message = format!("brout accepts request bodies up to {BODY_LIMIT} bytes (64 MiB) after decompression; the request is larger");
    Err(Error::new(413, "body_too_large", message))
}

/// Reads one byte past the limit, which is enough to refuse the body.
fn read_limited(from: impl Read) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    from.take(BODY_LIMIT as u64 + 1).read_to_end(&mut out)?;
    Ok(out)
}

fn gzip(data: &[u8]) -> io::Result<Vec<u8>> {
    if data.is_empty() {
        return Err(io::Error::other("EOF"));
    }
    read_limited(flate2::read::MultiGzDecoder::new(data))
}

fn zstd(data: &[u8]) -> io::Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new()); // zero frames, which Go reads as an empty body
    }
    let mut decoder = zstd::stream::read::Decoder::with_buffer(data)?;
    decoder.window_log_max(ZSTD_WINDOW_LOG)?;
    read_limited(decoder)
}

/// Why a body did not decompress, in the words of Go's readers for what a caller
/// can get wrong.
fn reason(err: &io::Error) -> String {
    match err.to_string().as_str() {
        _ if err.kind() == io::ErrorKind::UnexpectedEof => "unexpected EOF".into(),
        "invalid gzip header" => "gzip: invalid header".into(),
        "corrupt gzip stream does not have a matching checksum" => "gzip: invalid checksum".into(),
        "Unknown frame descriptor" => "invalid input: magic number mismatch".into(),
        text => text.into(),
    }
}
