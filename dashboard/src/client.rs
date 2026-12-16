//! The client seam: the UI talks to the proxy only through
//! [`GatewayClient`], so a fusion embedder can substitute its own
//! implementation (S3/S7). [`HttpGatewayClient`] is the loopback HTTP
//! implementation: `GET /stats` mapped through [`stats::parse_stats`], and
//! the `/admin/*` actions mapped through [`stats::parse_admin_response`].
//!
//! Unavailable is never zero: a transport failure or an unparseable body
//! becomes [`ClientError`], and the view renders [`stats::Snapshot::unavailable`]
//! — "sin conexión" — never fabricated zeros.

use std::sync::Arc;

use crate::actions::Action;
use crate::http::HttpClient;
use crate::stats::{parse_admin_response, parse_stats, EffectiveState, Snapshot};
use crate::url::{parse_loopback_url, UrlError};

/// Why a call to the proxy failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The proxy could not be reached, or answered something unparseable.
    /// The dashboard shows "sin conexión" — never zero pressure.
    Unavailable(String),
    /// The proxy answered with an error (4xx/5xx or an error shape).
    Server(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Unavailable(reason) => write!(f, "sin conexión: {reason}"),
            ClientError::Server(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// The proxy surface the dashboard needs. Object-safe by design: the view
/// holds an `Arc<dyn GatewayClient>`.
pub trait GatewayClient: Send + Sync {
    /// One `GET /stats` scrape, mapped.
    fn fetch_stats(&self) -> Result<Snapshot, ClientError>;
    /// One `/admin/*` call; the result is the server's effective-state
    /// response (S10), shown as the receipt after every action.
    fn apply_action(&self, action: &Action) -> Result<EffectiveState, ClientError>;
}

/// The loopback HTTP implementation.
pub struct HttpGatewayClient {
    http: HttpClient,
}

impl HttpGatewayClient {
    /// Build from a base URL string. The URL must pass the loopback guard
    /// ([`parse_loopback_url`]); anything else is refused here, before any
    /// socket is opened.
    pub fn new(base_url: &str) -> Result<Arc<Self>, UrlError> {
        let base = parse_loopback_url(base_url)?;
        Ok(Arc::new(HttpGatewayClient {
            http: HttpClient::new(base),
        }))
    }
}

impl GatewayClient for HttpGatewayClient {
    fn fetch_stats(&self) -> Result<Snapshot, ClientError> {
        let response = self
            .http
            .get("/stats")
            .map_err(|err| ClientError::Unavailable(err.to_string()))?;
        if response.status != 200 {
            return Err(ClientError::Server(format!(
                "GET /stats respondió HTTP {}",
                response.status
            )));
        }
        parse_stats(&response.body).map_err(|err| {
            ClientError::Unavailable(format!("respuesta /stats no reconocida: {err}"))
        })
    }

    fn apply_action(&self, action: &Action) -> Result<EffectiveState, ClientError> {
        let response = self
            .http
            .post_json(action.path(), &action.body())
            .map_err(|err| ClientError::Unavailable(err.to_string()))?;
        match parse_admin_response(response.status, &response.body) {
            Ok(state) => Ok(state),
            Err(err) => Err(ClientError::Server(err.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::{limits_action, RpmChoice};
    use std::io::Write;
    use std::net::TcpListener;

    /// One-shot loopback server answering with `response`; returns the
    /// base URL string and the captured raw request.
    fn server(response: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::{BufRead, Read as _};
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut raw = String::new();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    raw.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                // Drain the request body: closing with unread received data
                // makes the kernel send a RST, which would race the response
                // the client is still reading.
                let mut body = vec![0u8; content_length];
                let _ = reader.read_exact(&mut body);
                let _ = tx.send(raw);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{port}"), rx)
    }

    const STATS_BODY: &str = r#"{"requests_served":7,"errors":0,"common":{"requests_total":7,"requests_failed_total":0,"requests_rejected_total":0},"window":{"count":1,"avg_ttft_ms":300,"min_ttft_ms":300,"avg_tok_s":12.5},"limiter":{"in_use":2,"max_concurrent":8,"admitted_total":7,"shed_total":1,"timed_out_total":0,"shadow_blocked_total":0,"wait_nanos_total":0,"oldest_wait_ms":null,"enforced":true},"tokens":{"reserved":10,"max_tokens_per_minute":24000,"prompt_tokens_total":0,"completion_tokens_total":0,"reasoning_tokens_total":0,"cached_tokens_total":0}}"#;

    #[test]
    fn fetch_stats_maps_a_live_scrape() {
        let body = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{STATS_BODY}\n"
        );
        let (url, _rx) = server(Box::leak(body.into_boxed_str()));
        let client = HttpGatewayClient::new(&url).unwrap();
        let snapshot = client.fetch_stats().expect("fetch must succeed");
        assert!(snapshot.is_connected());
        assert_eq!(snapshot.in_use, Some(2));
        assert_eq!(snapshot.shed_total, Some(1));
        // No adaptive section: occupancy fallback 2/8 = 0.25.
        assert_eq!(snapshot.pressure, Some(0.25));
    }

    #[test]
    fn unreachable_proxy_is_unavailable_never_zero() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let client = HttpGatewayClient::new(&format!("http://127.0.0.1:{port}")).unwrap();
        match client.fetch_stats() {
            Err(ClientError::Unavailable(_)) => {}
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn apply_action_returns_the_effective_state_receipt() {
        let body = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"ok\":true,\"limiter\":{\"in_use\":2,\"max_concurrent\":10,\"rpm_limit\":240,\"shed_total\":1,\"timed_out_total\":0,\"shadow_blocked_total\":0,\"wait_nanos_total\":0,\"oldest_wait_ms\":null,\"enforced\":true}}\n";
        let (url, rx) = server(body);
        let client = HttpGatewayClient::new(&url).unwrap();
        let action = limits_action(Some(10), Some(RpmChoice::Value(240)));
        let state = client.apply_action(&action).expect("apply must succeed");
        assert_eq!(state.max_concurrent, Some(10));
        assert_eq!(state.rpm_limit, Some(240));
        assert_eq!(state.enforced, Some(true));
        let raw = rx.recv().unwrap();
        assert!(raw.starts_with("POST /admin/limits HTTP/1.1"));
        assert!(!raw.to_lowercase().contains("authorization"));
    }

    #[test]
    fn server_error_becomes_a_server_client_error() {
        let body = "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"max_concurrent must be at least 1\"}}\n";
        let (url, _rx) = server(body);
        let client = HttpGatewayClient::new(&url).unwrap();
        match client.apply_action(&limits_action(Some(0), None)) {
            Err(ClientError::Server(message)) => {
                assert!(message.contains("at least 1"), "got: {message}")
            }
            other => panic!("expected Server error, got {other:?}"),
        }
    }

    #[test]
    fn non_loopback_base_url_is_refused_before_any_socket() {
        assert!(HttpGatewayClient::new("http://10.0.0.1:8082").is_err());
        assert!(HttpGatewayClient::new("https://127.0.0.1:8082").is_err());
        assert!(HttpGatewayClient::new("http://user:pass@127.0.0.1:8082").is_err());
        assert!(HttpGatewayClient::new("http://127.0.0.1:8082").is_ok());
    }
}
