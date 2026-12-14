//! Typed errors for the HTTP boundary.
//!
//! A minimal structural change, not a crate-wide refactor: the error type the
//! `http` module raises at the upstream boundary carries a kind and, when the
//! upstream answered, its status code, so callers can tell 401 from 429 from
//! 5xx without parsing rendered text. The `From` impls keep the existing
//! `Result<_, String>` call sites compiling unchanged, and `From<Error> for
//! String` lets http-internal functions keep their string returns.

use std::fmt::Display;

/// What went wrong, coarse enough to route on without exposing wire details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The upstream server answered with an error status.
    Upstream,
    /// Malformed data on the wire.
    Protocol,
    /// Transport failure: connect, read or write.
    Transport,
    /// Anything else.
    Other,
}

/// An error at the HTTP boundary: a kind, the HTTP status when the upstream
/// answered one, and a human-readable message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub status: Option<u16>,
    pub message: String,
}

impl Error {
    pub fn new(kind: ErrorKind, status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            kind,
            status,
            message: message.into(),
        }
    }

    /// The upstream rejected the credentials (401).
    pub fn is_unauthorized(&self) -> bool {
        self.status == Some(401)
    }

    /// The upstream rate-limited the request (429).
    pub fn is_rate_limited(&self) -> bool {
        self.status == Some(429)
    }

    /// The upstream failed on its side (any 5xx).
    pub fn is_server_error(&self) -> bool {
        matches!(self.status, Some(status) if (500..=599).contains(&status))
    }
}

/// The kind an upstream status maps to.
pub fn kind_of_status(status: u16) -> ErrorKind {
    match status {
        400..=499 => ErrorKind::Upstream,
        500..=599 => ErrorKind::Upstream,
        _ => ErrorKind::Other,
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::new(ErrorKind::Other, None, message)
    }
}

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::new(ErrorKind::Other, None, message)
    }
}

impl From<Error> for String {
    fn from(error: Error) -> Self {
        error.message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_message_and_keeps_the_status() {
        let error = Error::new(
            ErrorKind::Upstream,
            Some(429),
            "upstream returned 429: slow down",
        );
        assert_eq!(error.to_string(), "upstream returned 429: slow down");
        assert!(error.is_rate_limited());
        assert!(!error.is_unauthorized());
        assert!(!error.is_server_error());
    }

    #[test]
    fn distinguishes_401_429_and_5xx_by_status() {
        let unauthorized = Error::new(ErrorKind::Upstream, Some(401), "bad key");
        assert!(unauthorized.is_unauthorized());
        let server = Error::new(ErrorKind::Upstream, Some(503), "boom");
        assert!(server.is_server_error());
        assert!(kind_of_status(503) == ErrorKind::Upstream);
        assert!(kind_of_status(401) == ErrorKind::Upstream);
    }

    #[test]
    fn strings_convert_without_a_status() {
        let error: Error = "plain failure".into();
        assert_eq!(error.kind, ErrorKind::Other);
        assert_eq!(error.status, None);
        let error: Error = String::from("owned failure").into();
        assert_eq!(error.message, "owned failure");
        // Round-trip back to String keeps existing Result<_, String> sites whole.
        let text: String = error.into();
        assert_eq!(text, "owned failure");
    }
}
