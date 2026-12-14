//! Minimal HTTP/1.1 client over a plain TCP socket.
//!
//! OMLX runs on loopback, so TLS is out of scope and `std` is enough. Every
//! response is streamed through a sink, which is what lets `chat` print SSE
//! deltas as they arrive instead of buffering a whole generation.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};

use crate::config::{Endpoint, CONNECT_TIMEOUT, READ_TIMEOUT};
use crate::errors::{self, Error};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Cap on a buffered response body. `read_to_vec` exists for the commands
/// that need the whole answer (`chat --json`, `e2e`, `stats`); without a cap
/// a hostile upstream can OOM the client. 256 MB is generous enough that no
/// real model answer ever hits it.
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

impl ResponseHead {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    Chunked,
    Length(usize),
    UntilEof,
}

pub fn framing_of(head: &ResponseHead) -> Framing {
    if let Some(value) = head.header("transfer-encoding") {
        if value.to_ascii_lowercase().contains("chunked") {
            return Framing::Chunked;
        }
    }
    if let Some(value) = head.header("content-length") {
        if let Ok(length) = value.trim().parse::<usize>() {
            return Framing::Length(length);
        }
    }
    Framing::UntilEof
}

pub struct Request<'a> {
    pub method: &'a str,
    /// Request target, already joined with the endpoint path (query included).
    pub path: &'a str,
    pub api_key: Option<&'a str>,
    pub body: Option<&'a [u8]>,
    pub content_type: Option<&'a str>,
}

pub struct Connection {
    reader: BufReader<TcpStream>,
    pub head: ResponseHead,
    pub framing: Framing,
}

impl Connection {
    pub fn read_body(
        &mut self,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), String> {
        read_body(&mut self.reader, self.framing, sink)
            .map_err(|err| format!("reading response body: {err}"))
    }

    pub fn read_to_vec(&mut self) -> Result<Vec<u8>, String> {
        read_to_vec_capped(&mut self.reader, self.framing, MAX_RESPONSE_BYTES)
            .map_err(|err| format!("reading response body: {err}"))
    }
}

/// Buffer a whole body, refusing to grow past `cap` bytes: the error names
/// the cap so a truncated stream is never mistaken for a short answer.
fn read_to_vec_capped<R: BufRead>(
    reader: &mut R,
    framing: Framing,
    cap: usize,
) -> io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    read_body(reader, framing, &mut |chunk| {
        if buffer.len() + chunk.len() > cap {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("response body exceeds the {cap}-byte cap"),
            ));
        }
        buffer.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(buffer)
}

pub fn open(endpoint: &Endpoint, request: &Request) -> Result<Connection, String> {
    // An IPv6 literal keeps its brackets in the URL and the Host header;
    // the resolver wants the bare address.
    let host = endpoint
        .host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(endpoint.host.as_str());
    let address = (host, endpoint.port)
        .to_socket_addrs()
        .map_err(|err| format!("cannot resolve {}: {err}", endpoint.authority()))?
        .next()
        .ok_or_else(|| format!("cannot resolve {}", endpoint.authority()))?;

    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).map_err(|err| {
        format!(
            "cannot reach {}: {err} (is OMLX running?)",
            endpoint.authority()
        )
    })?;
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_nodelay(true);

    write_request(&mut stream, endpoint, request)
        .map_err(|err| format!("sending request to {}: {err}", endpoint.authority()))?;

    let mut reader = BufReader::new(stream);
    let head = read_head(&mut reader).map_err(|err| format!("reading response head: {err}"))?;
    let framing = framing_of(&head);
    Ok(Connection {
        reader,
        head,
        framing,
    })
}

/// Convenience wrapper: open, require 200, return the whole body.
pub fn request_body(endpoint: &Endpoint, request: &Request) -> Result<Vec<u8>, String> {
    let mut connection = open(endpoint, request)?;
    let body = connection.read_to_vec()?;
    if connection.head.status != 200 {
        return Err(upstream_error(connection.head.status, &body));
    }
    Ok(body)
}

pub fn upstream_error(status: u16, body: &[u8]) -> String {
    upstream_failure(status, body).to_string()
}

/// The typed form of the upstream error: the status is exposed as a field and
/// the kind routes 4xx/5xx without anyone parsing rendered text (see
/// `Error::is_unauthorized`, `is_rate_limited`, `is_server_error`).
pub fn upstream_failure(status: u16, body: &[u8]) -> Error {
    let detail = extract_error_message(body).unwrap_or_else(|| {
        let text = String::from_utf8_lossy(body).trim().to_string();
        if text.is_empty() {
            "empty response".to_string()
        } else {
            truncate(&text, 300)
        }
    });
    Error::new(
        errors::kind_of_status(status),
        Some(status),
        format!("upstream returned {status}: {detail}"),
    )
}

fn extract_error_message(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    for pointer in ["/error/message", "/error", "/message"] {
        if let Some(text) = value.pointer(pointer).and_then(serde_json::Value::as_str) {
            if !text.trim().is_empty() {
                return Some(truncate(text, 300));
            }
        }
    }
    None
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

fn write_request(stream: &mut TcpStream, endpoint: &Endpoint, request: &Request) -> io::Result<()> {
    let mut head = String::new();
    head.push_str(&format!("{} {} HTTP/1.1\r\n", request.method, request.path));
    head.push_str(&format!("Host: {}\r\n", endpoint.authority()));
    head.push_str(&format!("User-Agent: omlx/{VERSION}\r\n"));
    head.push_str("Accept: application/json\r\n");
    head.push_str("Accept-Encoding: identity\r\n");
    head.push_str("Connection: close\r\n");
    if let Some(key) = request.api_key {
        head.push_str(&format!("Authorization: Bearer {key}\r\n"));
    }
    if let Some(body) = request.body {
        let content_type = request.content_type.unwrap_or("application/json");
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if let Some(body) = request.body {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn read_head<R: BufRead>(reader: &mut R) -> io::Result<ResponseHead> {
    let head_text = read_raw_head(reader)?;
    parse_head(&head_text)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed response head"))
}

/// Read head bytes up to (and excluding) the blank line that ends them.
fn read_raw_head<R: BufRead>(reader: &mut R) -> io::Result<String> {
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let mut line: Vec<u8> = Vec::new();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before status line",
            ));
        }
        buffer.extend_from_slice(&line);
        if buffer.len() > MAX_HEAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response head too large",
            ));
        }
        let text = String::from_utf8_lossy(&line).to_string();
        if text.trim().is_empty() && buffer.len() > line.len() {
            // blank line: end of head
            return Ok(String::from_utf8_lossy(&buffer).to_string());
        }
    }
}

pub fn parse_head(raw: &str) -> Option<ResponseHead> {
    let mut lines = raw.lines();
    let status_line = lines.next()?;
    let status = status_line.split_whitespace().nth(1)?.parse::<u16>().ok()?;
    let mut headers = Vec::new();
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Some(ResponseHead { status, headers })
}

/// An inbound request head, as `serve` reads it from a client.
#[derive(Debug)]
pub struct RequestHead {
    pub method: String,
    /// Request target exactly as sent, query string included.
    pub path: String,
    pub headers: Vec<(String, String)>,
}

impl RequestHead {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Parse a raw inbound request head: `METHOD /target HTTP/1.1` plus headers.
pub fn parse_request_head(raw: &str) -> Option<RequestHead> {
    let mut lines = raw.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Some(RequestHead {
        method,
        path,
        headers,
    })
}

/// Read one inbound request head from the wire, headers included.
pub fn read_request_head<R: BufRead>(reader: &mut R) -> io::Result<RequestHead> {
    let raw = read_raw_head(reader)?;
    parse_request_head(&raw)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed request head"))
}

/// Write a response head to a client, with optional extra headers. The body
/// that follows is delimited by closing the connection, which is what makes
/// SSE passthrough work.
pub fn write_response_head(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    extra_headers: &[(&str, String)],
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nConnection: close\r\n",
        reason(status)
    );
    for (name, value) in extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

/// Reason phrases for the statuses this binary emits itself. Upstream statuses
/// pass through with their code; the phrase is cosmetic.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

pub fn read_body<R: BufRead>(
    reader: &mut R,
    framing: Framing,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    match framing {
        Framing::Length(length) => read_exact_length(reader, length, sink),
        Framing::Chunked => read_chunked(reader, sink),
        Framing::UntilEof => read_until_eof(reader, sink),
    }
}

fn read_exact_length<R: BufRead>(
    reader: &mut R,
    length: usize,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut remaining = length;
    let mut buffer = vec![0u8; 16 * 1024];
    while remaining > 0 {
        let want = remaining.min(buffer.len());
        let read = reader.read(&mut buffer[..want])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed mid-body",
            ));
        }
        sink(&buffer[..read])?;
        remaining -= read;
    }
    Ok(())
}

fn read_until_eof<R: BufRead>(
    reader: &mut R,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        sink(&buffer[..read])?;
    }
}

/// Decode a `Transfer-Encoding: chunked` body, forwarding payload bytes only.
pub fn read_chunked<R: BufRead>(
    reader: &mut R,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    loop {
        let mut line: Vec<u8> = Vec::new();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated chunked body",
            ));
        }
        let text = String::from_utf8_lossy(&line).to_string();
        let size_field = text.trim();
        if size_field.is_empty() {
            // Tolerate a stray CRLF between chunks.
            continue;
        }
        let size_hex = size_field.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid chunk size {size_hex:?}"),
            )
        })?;
        if size == 0 {
            // Consume optional trailers up to the closing blank line.
            loop {
                let mut trailer: Vec<u8> = Vec::new();
                if reader.read_until(b'\n', &mut trailer)? == 0 {
                    return Ok(());
                }
                if String::from_utf8_lossy(&trailer).trim().is_empty() {
                    return Ok(());
                }
            }
        }
        let mut payload = vec![0u8; size];
        reader.read_exact(&mut payload)?;
        sink(&payload)?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if &crlf != b"\r\n" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing CRLF after chunk",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::ErrorKind;
    use std::io::Cursor;

    fn collect(input: &[u8], framing: Framing) -> (Vec<u8>, usize) {
        let mut reader = Cursor::new(input.to_vec());
        let mut body = Vec::new();
        let mut calls = 0usize;
        read_body(&mut reader, framing, &mut |chunk| {
            calls += 1;
            body.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        (body, calls)
    }

    #[test]
    fn decodes_chunked_body() {
        let raw = b"5\r\nHola,\r\n7\r\n mundo!\r\n0\r\n\r\n";
        let (body, _) = collect(raw, Framing::Chunked);
        assert_eq!(body, b"Hola, mundo!");
    }

    #[test]
    fn decodes_chunked_body_with_extensions_and_trailers() {
        let raw = b"4;name=value\r\nHola\r\n3\r\n, m\r\n5\r\nundo!\r\n0\r\nX-Trace: abc\r\n\r\n";
        let (body, _) = collect(raw, Framing::Chunked);
        assert_eq!(body, b"Hola, mundo!");
    }

    #[test]
    fn rejects_invalid_chunk_size() {
        let mut reader = Cursor::new(b"zz\r\nabc".to_vec());
        let mut sink = |_: &[u8]| Ok(());
        assert!(read_chunked(&mut reader, &mut sink).is_err());
    }

    #[test]
    fn reads_content_length_body() {
        let (body, _) = collect(b"Hola, mundo", Framing::Length(11));
        assert_eq!(body, b"Hola, mundo");
    }

    #[test]
    fn reads_until_eof() {
        let (body, _) = collect(b"data: x\n\n", Framing::UntilEof);
        assert_eq!(body, b"data: x\n\n");
    }

    #[test]
    fn parses_head_and_prefers_chunked_over_length() {
        let head = parse_head(
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .unwrap();
        assert_eq!(head.status, 200);
        assert_eq!(framing_of(&head), Framing::Chunked);
        let head = parse_head("HTTP/1.1 401 Unauthorized\r\nContent-Length: 9\r\n\r\n").unwrap();
        assert_eq!(head.status, 401);
        assert_eq!(framing_of(&head), Framing::Length(9));
        let head = parse_head("HTTP/1.1 200 OK\r\n\r\n").unwrap();
        assert_eq!(framing_of(&head), Framing::UntilEof);
    }

    #[test]
    fn extracts_upstream_error_message() {
        let err = upstream_error(401, br#"{"error":{"message":"invalid api key"}}"#);
        assert_eq!(err, "upstream returned 401: invalid api key");
        let err = upstream_error(500, b"boom");
        assert_eq!(err, "upstream returned 500: boom");
        let err = upstream_error(503, b"");
        assert_eq!(err, "upstream returned 503: empty response");
    }

    #[test]
    fn the_typed_upstream_error_exposes_status_and_class() {
        let error = upstream_failure(401, br#"{"error":{"message":"invalid api key"}}"#);
        assert_eq!(error.status, Some(401));
        assert_eq!(error.kind, ErrorKind::Upstream);
        assert!(error.is_unauthorized());
        let error = upstream_failure(429, b"slow down");
        assert!(error.is_rate_limited());
        assert_eq!(error.status, Some(429));
        let error = upstream_failure(503, b"");
        assert!(error.is_server_error());
        // The typed and string forms render identically.
        assert_eq!(
            upstream_failure(500, b"boom").to_string(),
            upstream_error(500, b"boom")
        );
    }

    #[test]
    fn a_buffered_body_past_the_cap_is_refused_with_the_cap_named() {
        // The production cap is 256 MB; the mechanism is tested at a small cap.
        let mut reader = Cursor::new(b"0123456789".to_vec());
        let err = read_to_vec_capped(&mut reader, Framing::Length(10), 4).unwrap_err();
        assert!(err.to_string().contains("4-byte cap"), "{err}");
        // Exactly at the cap still buffers.
        let mut reader = Cursor::new(b"0123".to_vec());
        assert_eq!(
            read_to_vec_capped(&mut reader, Framing::Length(4), 4).unwrap(),
            b"0123"
        );
        // Well under the cap: unchanged behaviour.
        let mut reader = Cursor::new(b"hola".to_vec());
        assert_eq!(
            read_to_vec_capped(&mut reader, Framing::Length(4), MAX_RESPONSE_BYTES).unwrap(),
            b"hola"
        );
    }

    #[test]
    fn an_ipv6_host_resolves_without_its_brackets() {
        // The bracket stripping `open` does, in isolation: the resolver form
        // of `[::1]` is `::1`.
        let endpoint = crate::config::parse_base_url("http://[::1]:8000/v1").unwrap();
        let bare = endpoint
            .host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(endpoint.host.as_str());
        assert_eq!(bare, "::1");
        assert_eq!(
            bare.parse::<std::net::IpAddr>().unwrap(),
            std::net::IpAddr::V6("::1".parse().unwrap())
        );
    }

    #[test]
    fn parses_an_inbound_request_head() {
        let head = parse_request_head(
            "POST /v1/chat/completions?x=1 HTTP/1.1\r\nHost: 127.0.0.1:8082\r\nContent-Length: 5\r\n\r\n",
        )
        .unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/v1/chat/completions?x=1");
        assert_eq!(head.header("content-length"), Some("5"));
        assert_eq!(head.header("authorization"), None);
    }

    #[test]
    fn rejects_a_malformed_request_head() {
        assert!(parse_request_head("nonsense").is_none());
    }
}
