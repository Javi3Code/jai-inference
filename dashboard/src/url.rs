//! Loopback-only base URL guard (S10).
//!
//! The dashboard talks to the omlx proxy over plain HTTP on the loopback
//! interface and never carries credentials. This module is the pure gate:
//! every base URL the client will ever dial must pass [`parse_loopback_url`]
//! first.

use std::fmt;

/// A validated loopback base URL: an IP host and a port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUrl {
    /// The loopback IP to dial, normalised: `127.0.0.1`-range IPv4 or `::1`.
    pub host: String,
    pub port: u16,
}

impl BaseUrl {
    /// The `Host` header value for this URL.
    pub fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Why a base URL was refused. Messages are developer-facing (English); the
/// UI copy they surface is Spanish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlError {
    /// Missing or non-`http` scheme (`https` is refused: no TLS stack).
    NotHttp(String),
    /// The host is not a loopback address.
    NotLoopback(String),
    /// The URL carries userinfo (`user:pass@`): credentials are never read.
    UserInfo,
    /// The URL carries a path prefix or query/fragment: the client owns the
    /// request paths (`/stats`, `/admin/*`).
    PathPrefix(String),
    /// The port is missing, zero or out of range.
    BadPort(String),
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UrlError::NotHttp(s) => write!(f, "base URL must be plain http (no TLS stack): {s}"),
            UrlError::NotLoopback(s) => write!(f, "base URL host is not loopback: {s}"),
            UrlError::UserInfo => write!(f, "base URL must not carry credentials (user:pass@)"),
            UrlError::PathPrefix(s) => write!(f, "base URL must not carry a path prefix: {s}"),
            UrlError::BadPort(s) => write!(f, "base URL port is invalid: {s}"),
        }
    }
}

impl std::error::Error for UrlError {}

/// Parse and validate a base URL: plain `http`, loopback host only, no
/// credentials, no path prefix. `localhost` resolves to `127.0.0.1`;
/// `127.0.0.0/8` and `::1` are accepted as-is. A missing port defaults to
/// 80.
pub fn parse_loopback_url(raw: &str) -> Result<BaseUrl, UrlError> {
    let rest = match raw.strip_prefix("http://") {
        Some(rest) => rest,
        None if raw.starts_with("https://") => return Err(UrlError::NotHttp(raw.to_string())),
        None => return Err(UrlError::NotHttp(raw.to_string())),
    };
    // No credentials, ever: userinfo is refused before anything else.
    if rest.contains('@') {
        return Err(UrlError::UserInfo);
    }
    // Split authority from the rest: the client owns the request paths.
    let (authority, tail) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if !tail.is_empty() {
        // The client owns the request paths (/stats, /admin/*): no path
        // prefix, query or fragment is accepted.
        return Err(UrlError::PathPrefix(tail.to_string()));
    }
    if authority.contains('?') || authority.contains('#') {
        return Err(UrlError::PathPrefix(authority.to_string()));
    }
    // Host and port.
    let (host_part, port_part) = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal: [::1] or [::1]:port
        match stripped.find(']') {
            Some(close) => {
                let host = &stripped[..close];
                let after = &stripped[close + 1..];
                let port = after.strip_prefix(':');
                (host, port)
            }
            None => return Err(UrlError::BadPort(authority.to_string())),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port_part {
        None => 80,
        Some(port) => {
            let port = port
                .parse::<u16>()
                .map_err(|_| UrlError::BadPort(port.to_string()))?;
            if port == 0 {
                return Err(UrlError::BadPort(port.to_string()));
            }
            port
        }
    };
    // Loopback only: 127.0.0.0/8, ::1, or localhost (→ 127.0.0.1).
    let host = if host_part.eq_ignore_ascii_case("localhost") {
        "127.0.0.1"
    } else if host_part == "::1" {
        "::1"
    } else {
        match host_part.parse::<std::net::Ipv4Addr>() {
            Ok(addr) if addr.is_loopback() => {
                // Leak-free normalisation: keep the canonical string.
                return Ok(BaseUrl {
                    host: addr.to_string(),
                    port,
                });
            }
            _ => return Err(UrlError::NotLoopback(host_part.to_string())),
        }
    };
    Ok(BaseUrl {
        host: host.to_string(),
        port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_loopback_forms() {
        let cases = [
            ("http://127.0.0.1:8082", "127.0.0.1", 8082u16),
            ("http://localhost:8082", "127.0.0.1", 8082),
            ("http://127.0.0.1", "127.0.0.1", 80),
            ("http://127.5.5.5:9999", "127.5.5.5", 9999),
            ("http://[::1]:8082", "::1", 8082),
        ];
        for (raw, host, port) in cases {
            let url = parse_loopback_url(raw)
                .unwrap_or_else(|err| panic!("{raw} must be accepted, got {err}"));
            assert_eq!(url.host, host, "host for {raw}");
            assert_eq!(url.port, port, "port for {raw}");
        }
    }

    #[test]
    fn refuses_non_loopback_and_credential_bearing_urls() {
        let refused = [
            "http://10.0.0.5:8082",
            "http://192.168.1.10:8082",
            "http://example.com:8082",
            "http://0.0.0.0:8082",
            "https://127.0.0.1:8082",
            "ftp://127.0.0.1:8082",
            "http://user:pass@127.0.0.1:8082",
            "http://127.0.0.1:8082/v1",
            "http://127.0.0.1:8082/stats",
            "http://127.0.0.1:8082/?x=1",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:0",
            "not a url",
            "",
        ];
        for raw in refused {
            assert!(
                parse_loopback_url(raw).is_err(),
                "{raw:?} must be refused by the loopback guard"
            );
        }
    }

    #[test]
    fn host_header_is_bracketed_for_ipv6() {
        let url = parse_loopback_url("http://[::1]:8082").unwrap();
        assert_eq!(url.host_header(), "[::1]:8082");
        let url = parse_loopback_url("http://127.0.0.1:8082").unwrap();
        assert_eq!(url.host_header(), "127.0.0.1:8082");
    }
}
