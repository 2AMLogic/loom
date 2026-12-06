//! HTTP/1.1 request framing, shared by the daemon's hand-rolled listeners
//! (#16519).
//!
//! `observability::otlp::relay::server` and `worker_spawn::egress_proxy::server`
//! both read requests off a raw [`tokio::net::TcpStream`]: the daemon has no
//! HTTP framework, and a handful of paths do not justify one. This is the one
//! copy of what such a listener must get right — a bounded request head, a
//! `Content-Length` or `chunked` body, and a refusal for every ambiguity in
//! between — so no listener's copy can drift behind another's. Nothing here
//! indexes, unwraps or trusts a length it did not check: a malformed request
//! cannot panic the daemon.
//!
//! What stays with each listener is policy: who may speak, how large a body is
//! acceptable, what a missing length means, and the status a refusal answers
//! with. [`FrameError`] is the framing verdict each of them maps from.

use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

/// Why a request could not be framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameError {
    /// The peer closed, or the connection failed, before the request was
    /// complete.
    Closed,
    /// Not HTTP/1.1 request framing: a broken request line or header, both
    /// framings at once, a transfer coding nothing here implements, or a body
    /// that is not the framing its head declared.
    BadRequest,
    /// Neither a `Content-Length` nor a `Transfer-Encoding`, where the
    /// listener requires one ([`MissingLength::RequireLength`]).
    LengthRequired,
    /// The head, or the body as declared or as it grew, is over the
    /// listener's cap. A declared length over the cap is refused before
    /// anything of the body is read.
    TooLarge,
}

/// What a request carrying neither `Content-Length` nor `Transfer-Encoding`
/// means to the listener reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MissingLength {
    /// No body: a bodyless `GET` is the ordinary shape of a forwarded request.
    Empty,
    /// [`FrameError::LengthRequired`], for a client that always declares its
    /// length and is refused when it does not.
    RequireLength,
}

/// A parsed request head. Header names are lower-cased.
#[derive(Debug)]
pub(crate) struct Head {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
}

impl Head {
    /// Parse the request line plus headers (everything before the blank line)
    /// as strict HTTP/1.x: single spaces between the request line's three
    /// parts, an `HTTP/1.` version, and header names that are neither empty
    /// nor carrying whitespace (a name that could be read two ways is how a
    /// request is smuggled). Anything else is not a request.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let mut lines = raw.split("\r\n");
        let mut parts = lines.next()?.split(' ');
        let method = parts.next().filter(|m| !m.is_empty())?.to_string();
        let target = parts.next().filter(|t| !t.is_empty())?.to_string();
        if !parts.next()?.starts_with("HTTP/1.") || parts.next().is_some() {
            return None;
        }
        let mut headers = Vec::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':')?;
            if name.is_empty() || name.contains(|c: char| c.is_ascii_whitespace()) {
                return None;
            }
            headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
        }
        Some(Head {
            method,
            target,
            headers,
        })
    }

    /// The target's path, without a query.
    pub(crate) fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    /// The single value of `name`, `None` when absent. A repeated header is
    /// refused: which copy wins is exactly the ambiguity request smuggling
    /// needs.
    pub(crate) fn single_header(&self, name: &str) -> Result<Option<&str>, FrameError> {
        let mut values = self
            .headers
            .iter()
            .filter(|(header, _)| header == name)
            .map(|(_, value)| value.as_str());
        let first = values.next();
        if values.next().is_some() {
            return Err(FrameError::BadRequest);
        }
        Ok(first)
    }
}

/// Read up to the blank line that ends the head. Returns the head and any
/// body bytes that arrived with it.
pub(crate) async fn read_head(
    stream: &mut TcpStream,
    max_head: usize,
) -> Result<(String, Vec<u8>), FrameError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8(buffer.get(..end).unwrap_or_default().to_vec())
                .map_err(|_| FrameError::BadRequest)?;
            let leftover = buffer.get(end + 4..).unwrap_or_default().to_vec();
            return Ok((head, leftover));
        }
        if buffer.len() > max_head {
            return Err(FrameError::TooLarge);
        }
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| FrameError::Closed)?;
        if read == 0 {
            return Err(FrameError::Closed);
        }
        buffer.extend_from_slice(chunk.get(..read).unwrap_or_default());
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Read more of the request into `buffer`.
async fn fill(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Result<(), FrameError> {
    let mut chunk = [0u8; 16 * 1024];
    let read = stream
        .read(&mut chunk)
        .await
        .map_err(|_| FrameError::Closed)?;
    if read == 0 {
        return Err(FrameError::Closed);
    }
    buffer.extend_from_slice(chunk.get(..read).unwrap_or_default());
    Ok(())
}

/// Read the body, never buffering more than `max_body` of it. A declared
/// length over the cap is refused before anything is read, and a request with
/// no length at all is whatever `missing_length` says it is.
pub(crate) async fn read_body(
    stream: &mut TcpStream,
    head: &Head,
    leftover: Vec<u8>,
    max_body: usize,
    missing_length: MissingLength,
) -> Result<Vec<u8>, FrameError> {
    let length = head.single_header("content-length")?;
    match head.single_header("transfer-encoding")? {
        Some(encoding) => {
            // Both framings at once is ambiguous; anything but plain
            // `chunked` is a coding this reader does not implement.
            if length.is_some() || !encoding.eq_ignore_ascii_case("chunked") {
                return Err(FrameError::BadRequest);
            }
            read_chunked(stream, leftover, max_body).await
        }
        None => {
            let Some(length) = length else {
                return match missing_length {
                    MissingLength::Empty => Ok(Vec::new()),
                    MissingLength::RequireLength => Err(FrameError::LengthRequired),
                };
            };
            let length: usize = length.parse().map_err(|_| FrameError::BadRequest)?;
            if length > max_body {
                return Err(FrameError::TooLarge);
            }
            let mut body = leftover;
            while body.len() < length {
                fill(stream, &mut body).await?;
            }
            body.truncate(length);
            Ok(body)
        }
    }
}

/// Decode a `chunked` body, capped at `max_body` decoded bytes. Trailers are
/// not read: nothing after the terminating chunk is needed.
async fn read_chunked(
    stream: &mut TcpStream,
    mut buffer: Vec<u8>,
    max_body: usize,
) -> Result<Vec<u8>, FrameError> {
    /// A chunk-size line longer than this is not a chunk-size line.
    const MAX_SIZE_LINE: usize = 256;
    let mut body = Vec::new();
    loop {
        let line_end = loop {
            if let Some(end) = find(&buffer, b"\r\n") {
                break end;
            }
            if buffer.len() > MAX_SIZE_LINE {
                return Err(FrameError::BadRequest);
            }
            fill(stream, &mut buffer).await?;
        };
        let line = std::str::from_utf8(buffer.get(..line_end).unwrap_or_default())
            .map_err(|_| FrameError::BadRequest)?;
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).map_err(|_| FrameError::BadRequest)?;
        buffer.drain(..line_end + 2);
        if size == 0 {
            return Ok(body);
        }
        if size > max_body.saturating_sub(body.len()) {
            return Err(FrameError::TooLarge);
        }
        // `size` is bounded by `max_body` here, so this cannot overflow.
        while buffer.len() < size + 2 {
            fill(stream, &mut buffer).await?;
        }
        body.extend_from_slice(buffer.get(..size).unwrap_or_default());
        if buffer.get(size..size + 2) != Some(b"\r\n".as_slice()) {
            return Err(FrameError::BadRequest);
        }
        buffer.drain(..size + 2);
    }
}

#[cfg(test)]
mod tests;
