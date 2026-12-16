//! Minimal loopback HTTP client for the proxy's read and admin surfaces.
//!
//! Plain HTTP over `TcpStream` on the loopback interface — no TLS stack, no
//! redirect chasing, no proxy environment. The client NEVER reads or sends
//! an `Authorization` header (S10: the guard is the loopback peer; there are
//! no credentials on this surface). Timeouts are bounded so a wedged proxy
//! can never hang the poller.

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::Value;

use crate::url::BaseUrl;

/// A parsed HTTP response: status code and body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawResponse {
    pub status: u16,
    pub body: String,
}

/// The loopback HTTP client. Constructed only from a validated
/// [`BaseUrl`] (the loopback guard is the only admission ticket).
#[derive(Debug, Clone)]
pub struct HttpClient {
    base: BaseUrl,
    connect_timeout: Duration,
    read_timeout: Duration,
}

impl HttpClient {
    /// Bounded timeouts: a wedged proxy costs one poll cycle, never a hang.
    pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
    pub const READ_TIMEOUT: Duration = Duration::from_secs(3);

    pub fn new(base: BaseUrl) -> Self {
        HttpClient {
            base,
            connect_timeout: HttpClient::CONNECT_TIMEOUT,
            read_timeout: HttpClient::READ_TIMEOUT,
        }
    }

    /// `GET path` — used for `/stats`.
    pub fn get(&self, path: &str) -> std::io::Result<RawResponse> {
        self.request("GET", path, None)
    }

    /// `POST path` with a JSON body — used for the `/admin/*` surface.
    /// No credentials are ever attached.
    pub fn post_json(&self, path: &str, body: &Value) -> std::io::Result<RawResponse> {
        self.request("POST", path, Some(body))
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> std::io::Result<RawResponse> {
        // The base URL passed the loopback guard before the client existed:
        // dial the loopback IP directly, no credentials, no redirects.
        let mut stream = TcpStream::connect_timeout(
            &self
                .base
                .host_header()
                .parse()
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?,
            self.connect_timeout,
        )?;
        stream.set_read_timeout(Some(self.read_timeout))?;
        stream.set_write_timeout(Some(self.read_timeout))?;

        let body_bytes = body.map(|body| body.to_string().into_bytes());
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n",
            self.base.host_header()
        );
        if let Some(bytes) = &body_bytes {
            request.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                bytes.len()
            ));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes())?;
        if let Some(bytes) = &body_bytes {
            stream.write_all(bytes)?;
        }
        stream.flush()?;

        // Read the response: status line, headers, then the body. The
        // proxy answers with `Connection: close`, so a missing
        // Content-Length means read-to-EOF.
        let mut reader = std::io::BufReader::new(stream);
        let mut status = None;
        let mut content_length = None;
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line)?;
            if read == 0 {
                break;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if status.is_none() {
                status = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse::<u16>().ok());
            } else if line.to_ascii_lowercase().starts_with("content-length:") {
                content_length = line
                    .split(':')
                    .nth(1)
                    .and_then(|value| value.trim().parse::<usize>().ok());
            }
        }
        let status = status.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "respuesta del proxy sin línea de estado",
            )
        })?;
        let mut body = String::new();
        match content_length {
            Some(length) => {
                let mut bytes = vec![0u8; length];
                reader.read_exact(&mut bytes)?;
                body = String::from_utf8_lossy(&bytes).into_owned();
            }
            None => {
                reader.read_to_string(&mut body)?;
            }
        }
        Ok(RawResponse { status, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// Spin a one-shot loopback server: accept one connection, capture the
    /// raw request, answer with `response`. Returns the base URL and a
    /// receiver for the captured raw request bytes.
    fn one_shot_server(response: &'static str) -> (BaseUrl, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut raw = String::new();
                // Request line + headers.
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    raw.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                // Body, if a Content-Length was announced.
                let length = raw
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|line| line.split(':').nth(1))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if length > 0 {
                    let mut body = vec![0u8; length];
                    use std::io::Read as _;
                    let _ = reader.read_exact(&mut body);
                    raw.push_str(&String::from_utf8_lossy(&body));
                }
                let _ = tx.send(raw);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (
            BaseUrl {
                host: "127.0.0.1".into(),
                port,
            },
            rx,
        )
    }

    const OK_STATS: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"limiter\":{\"in_use\":1,\"max_concurrent\":8,\"shed_total\":0,\"timed_out_total\":0,\"oldest_wait_ms\":null,\"enforced\":true}}\n";

    #[test]
    fn get_stats_roundtrips_and_never_sends_credentials() {
        let (base, rx) = one_shot_server(OK_STATS);
        let client = HttpClient::new(base);
        let response = client.get("/stats").expect("get must succeed");
        assert_eq!(response.status, 200);
        assert!(response.body.contains("\"limiter\""));
        let raw = rx.recv().expect("server captured the request");
        assert!(raw.starts_with("GET /stats HTTP/1.1"), "got: {raw}");
        assert!(
            !raw.to_lowercase().contains("authorization"),
            "the client must never send credentials: {raw}"
        );
    }

    #[test]
    fn post_json_sends_the_body_and_no_credentials() {
        let response_body =
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"ok\":true,\"limiter\":{\"max_concurrent\":10,\"rpm_limit\":240,\"enforced\":true}}\n";
        let (base, rx) = one_shot_server(response_body);
        let client = HttpClient::new(base);
        let body = serde_json::json!({"max_concurrent": 10});
        let response = client
            .post_json("/admin/limits", &body)
            .expect("post must succeed");
        assert_eq!(response.status, 200);
        let raw = rx.recv().expect("server captured the request");
        assert!(raw.starts_with("POST /admin/limits HTTP/1.1"), "got: {raw}");
        assert!(
            raw.to_lowercase()
                .contains("content-type: application/json"),
            "got: {raw}"
        );
        assert!(raw.contains(r#"{"max_concurrent":10}"#), "got: {raw}");
        assert!(
            !raw.to_lowercase().contains("authorization"),
            "the client must never send credentials: {raw}"
        );
    }

    #[test]
    fn unreachable_proxy_is_an_io_error_never_a_zero() {
        // Bind then drop: the port is closed, connect must fail.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let client = HttpClient::new(BaseUrl {
            host: "127.0.0.1".into(),
            port,
        });
        assert!(client.get("/stats").is_err(), "closed port must error");
    }

    #[test]
    fn error_status_is_reported_not_swallowed() {
        let response_body = "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"max_concurrent must be at least 1\"}}\n";
        let (base, _rx) = one_shot_server(response_body);
        let client = HttpClient::new(base);
        let response = client
            .post_json("/admin/limits", &serde_json::json!({"max_concurrent": 0}))
            .expect("transport succeeds even on 4xx");
        assert_eq!(response.status, 400);
        assert!(response.body.contains("at least 1"));
    }
}
