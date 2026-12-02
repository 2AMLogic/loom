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
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    const MAX_HEAD: usize = 1024;
    const MAX_BODY: usize = 64;

    /// A connected loopback pair: what is written on one side is what a
    /// listener reads on the other.
    async fn pair() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }

    /// Frame `request` as a listener does — head, then body — keeping the
    /// peer connected until the body has been read.
    async fn framed(
        request: &[u8],
        max_body: usize,
        missing: MissingLength,
    ) -> Result<Vec<u8>, FrameError> {
        let (mut client, mut server) = pair().await;
        client.write_all(request).await.unwrap();
        read_frame(&mut server, max_body, missing).await
    }

    async fn read_frame(
        server: &mut TcpStream,
        max_body: usize,
        missing: MissingLength,
    ) -> Result<Vec<u8>, FrameError> {
        let (raw, leftover) = read_head(server, MAX_HEAD).await?;
        let head = Head::parse(&raw).ok_or(FrameError::BadRequest)?;
        read_body(server, &head, leftover, max_body, missing).await
    }

    const CHUNKED: &str = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";

    #[test]
    fn a_head_is_parsed_with_lower_cased_names_and_trimmed_values() {
        let head = Head::parse(
            "POST /v1/logs?q=1 HTTP/1.1\r\nHost: x\r\nContent-Type:  application/json \r\n",
        )
        .unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.target, "/v1/logs?q=1");
        assert_eq!(head.path(), "/v1/logs");
        assert_eq!(head.headers.len(), 2);
        assert_eq!(head.single_header("content-type"), Ok(Some("application/json")));
        assert_eq!(head.single_header("absent"), Ok(None));
        assert_eq!(Head::parse("GET / HTTP/1.0\r\n").unwrap().method, "GET");
        assert_eq!(Head::parse("GET /?a=1 HTTP/1.1").unwrap().path(), "/");
    }

    #[test]
    fn a_request_line_that_is_not_strict_http1_is_not_a_request() {
        for raw in [
            "",
            "POST",
            "POST /v1/logs",
            "POST /v1/logs HTTP/2",
            "POST /v1/logs SPDY/3",
            "POST /v1/logs HTTP/1.1 extra",
            "POST  /v1/logs HTTP/1.1",
            "POST  HTTP/1.1",
        ] {
            assert!(Head::parse(raw).is_none(), "{raw:?}");
        }
    }

    #[test]
    fn a_header_line_that_could_be_read_two_ways_is_not_a_request() {
        for raw in [
            "GET / HTTP/1.1\r\nno-colon",
            "GET / HTTP/1.1\r\n: value",
            "GET / HTTP/1.1\r\nHost : x",
            "GET / HTTP/1.1\r\nX-Bad\tName: x",
        ] {
            assert!(Head::parse(raw).is_none(), "{raw:?}");
        }
    }

    #[test]
    fn a_repeated_header_is_refused_rather_than_read_one_way() {
        let head = Head::parse("POST / HTTP/1.1\r\nX-A: 1\r\nX-B: 1\r\nX-A: 2").unwrap();
        assert_eq!(head.single_header("x-a"), Err(FrameError::BadRequest));
        assert_eq!(head.single_header("x-b"), Ok(Some("1")));
    }

    #[tokio::test]
    async fn the_head_is_returned_with_whatever_of_the_body_arrived_with_it() {
        let (mut client, mut server) = pair().await;
        client
            .write_all(b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}")
            .await
            .unwrap();
        let (raw, leftover) = read_head(&mut server, MAX_HEAD).await.unwrap();
        assert_eq!(raw, "POST / HTTP/1.1\r\nContent-Length: 2");
        assert_eq!(leftover, b"{}");
    }

    #[tokio::test]
    async fn a_head_that_is_not_utf8_or_over_the_cap_or_never_arrives_is_refused() {
        let (mut client, mut server) = pair().await;
        client
            .write_all(b"POST / HTTP/1.1\r\nX-Bad: \xff\xfe\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(read_head(&mut server, MAX_HEAD).await, Err(FrameError::BadRequest));

        let (mut client, mut server) = pair().await;
        let oversized = format!("POST / HTTP/1.1\r\nX-Pad: {}\r\n\r\n", "a".repeat(8 * 1024));
        client.write_all(oversized.as_bytes()).await.unwrap();
        assert_eq!(read_head(&mut server, MAX_HEAD).await, Err(FrameError::TooLarge));

        let (client, mut server) = pair().await;
        drop(client);
        assert_eq!(read_head(&mut server, MAX_HEAD).await, Err(FrameError::Closed));
    }

    #[tokio::test]
    async fn a_content_length_body_is_read_whole_and_no_longer() {
        let request = &b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello, next request"[..];
        for missing in [MissingLength::Empty, MissingLength::RequireLength] {
            assert_eq!(framed(request, MAX_BODY, missing).await, Ok(b"hello".to_vec()));
        }
    }

    #[tokio::test]
    async fn a_body_cut_off_before_its_declared_length_is_declared_lost() {
        let (mut client, mut server) = pair().await;
        client
            .write_all(b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nab")
            .await
            .unwrap();
        drop(client);
        assert_eq!(
            read_frame(&mut server, MAX_BODY, MissingLength::RequireLength).await,
            Err(FrameError::Closed)
        );
    }

    #[tokio::test]
    async fn a_declared_length_past_the_cap_or_not_a_number_is_refused() {
        let declared = &b"POST / HTTP/1.1\r\nContent-Length: 65\r\n\r\n"[..];
        assert_eq!(
            framed(declared, MAX_BODY, MissingLength::RequireLength).await,
            Err(FrameError::TooLarge)
        );
        let not_a_number = &b"POST / HTTP/1.1\r\nContent-Length: two\r\n\r\n"[..];
        assert_eq!(
            framed(not_a_number, MAX_BODY, MissingLength::RequireLength).await,
            Err(FrameError::BadRequest)
        );
        let twice = &b"POST / HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}"[..];
        assert_eq!(
            framed(twice, MAX_BODY, MissingLength::RequireLength).await,
            Err(FrameError::BadRequest)
        );
    }

    #[tokio::test]
    async fn a_missing_length_is_an_empty_body_or_a_refusal_as_the_listener_decides() {
        let request = &b"POST / HTTP/1.1\r\n\r\n"[..];
        assert_eq!(framed(request, MAX_BODY, MissingLength::Empty).await, Ok(Vec::new()));
        assert_eq!(
            framed(request, MAX_BODY, MissingLength::RequireLength).await,
            Err(FrameError::LengthRequired)
        );
    }

    #[tokio::test]
    async fn a_chunked_body_is_reassembled_with_extensions_and_without_its_trailers() {
        let request = &b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n\
                         5;ext=1\r\nhello\r\n7\r\n, world\r\n0\r\n\r\nx-trailer: ignored\r\n\r\n"[..];
        for missing in [MissingLength::Empty, MissingLength::RequireLength] {
            assert_eq!(framed(request, MAX_BODY, missing).await, Ok(b"hello, world".to_vec()));
        }
        let empty = format!("{CHUNKED}0\r\n\r\n");
        assert_eq!(
            framed(empty.as_bytes(), MAX_BODY, MissingLength::RequireLength).await,
            Ok(Vec::new())
        );
        // The coding's name is case-insensitive.
        let cased = "POST / HTTP/1.1\r\nTransfer-Encoding: Chunked\r\n\r\n1\r\na\r\n0\r\n\r\n";
        assert_eq!(
            framed(cased.as_bytes(), MAX_BODY, MissingLength::RequireLength).await,
            Ok(b"a".to_vec())
        );
    }

    #[tokio::test]
    async fn two_framings_at_once_or_an_unknown_coding_is_refused() {
        let both = &b"POST / HTTP/1.1\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n\
                       2\r\n{}\r\n0\r\n\r\n"[..];
        assert_eq!(framed(both, MAX_BODY, MissingLength::Empty).await, Err(FrameError::BadRequest));
        let gzip = &b"POST / HTTP/1.1\r\nTransfer-Encoding: gzip\r\n\r\n"[..];
        assert_eq!(framed(gzip, MAX_BODY, MissingLength::Empty).await, Err(FrameError::BadRequest));
        let twice =
            &b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n\
                        0\r\n\r\n"[..];
        assert_eq!(
            framed(twice, MAX_BODY, MissingLength::Empty).await,
            Err(FrameError::BadRequest)
        );
    }

    #[tokio::test]
    async fn a_chunk_size_past_the_cap_is_refused_without_being_added() {
        // `usize::MAX` itself, and the same size after a chunk is already
        // read — where an unchecked `body.len() + size` would wrap.
        for wire in ["ffffffffffffffff\r\n", "1\r\na\r\nffffffffffffffff\r\n"] {
            let request = format!("{CHUNKED}{wire}");
            assert_eq!(
                framed(request.as_bytes(), MAX_BODY, MissingLength::RequireLength).await,
                Err(FrameError::TooLarge),
                "{wire:?}"
            );
        }
        let mut growing = String::new();
        for _ in 0..3 {
            growing.push_str("20\r\n");
            growing.push_str(&"x".repeat(32));
            growing.push_str("\r\n");
        }
        let request = format!("{CHUNKED}{growing}0\r\n\r\n");
        assert_eq!(
            framed(request.as_bytes(), MAX_BODY, MissingLength::RequireLength).await,
            Err(FrameError::TooLarge)
        );
    }

    #[tokio::test]
    async fn a_chunk_that_is_not_framing_is_refused() {
        for wire in ["zz\r\n", "10000000000000000\r\n", "2\r\n{}XX0\r\n\r\n"] {
            let request = format!("{CHUNKED}{wire}");
            assert_eq!(
                framed(request.as_bytes(), MAX_BODY, MissingLength::RequireLength).await,
                Err(FrameError::BadRequest),
                "{wire:?}"
            );
        }
        // A chunk-size line that never ends is cut off at a bound, not
        // buffered until it does.
        let request = format!("{CHUNKED}{}", "a".repeat(300));
        assert_eq!(
            framed(request.as_bytes(), MAX_BODY, MissingLength::RequireLength).await,
            Err(FrameError::BadRequest)
        );
    }

    #[tokio::test]
    async fn a_chunked_body_cut_off_mid_chunk_is_declared_lost() {
        let (mut client, mut server) = pair().await;
        client
            .write_all(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel")
            .await
            .unwrap();
        drop(client);
        assert_eq!(
            read_frame(&mut server, MAX_BODY, MissingLength::RequireLength).await,
            Err(FrameError::Closed)
        );
    }
}
