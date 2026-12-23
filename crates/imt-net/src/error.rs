//! Error types for the network layer.

use thiserror::Error;

/// Errors produced by `MailBackend` implementations and helpers in this crate.
#[derive(Debug, Error)]
pub enum NetError {
    /// Failed to establish a TCP/TLS connection to the server.
    #[error("connect error: {0}")]
    Connect(String),

    /// Authentication was rejected by the server.
    #[error("auth error: {0}")]
    Auth(String),

    /// Server refused the session because too many IMAP connections are open.
    #[error("Mail server connection limit reached (other apps?): {0}")]
    ConnectionLimit(String),

    /// Protocol-level error (unexpected response, command failure, etc.).
    #[error("protocol error: {0}")]
    Protocol(String),

    /// UID FETCH returned no data — the UID is not in the selected mailbox.
    #[error("uid {0} not found")]
    UidNotFound(u32),

    /// TLS handshake or configuration error.
    #[error("tls error: {0}")]
    Tls(String),

    /// Failed to parse a server response or RFC 822 payload.
    #[error("parse error: {0}")]
    Parse(String),

    /// Underlying I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Catch-all for everything else.
    #[error("{0}")]
    Other(String),
}

impl NetError {
    /// Build an `Other` variant from any displayable value.
    pub fn other(msg: impl Into<String>) -> Self {
        NetError::Other(msg.into())
    }
}

/// Map an IMAP authenticate/login failure string to `Auth` or `ConnectionLimit`.
pub fn classify_imap_auth_failure(msg: impl Into<String>) -> NetError {
    let msg = msg.into();
    if is_connection_limit_message(&msg) {
        NetError::ConnectionLimit(msg)
    } else {
        NetError::Auth(msg)
    }
}

fn is_connection_limit_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("too many simultaneous connections")
        || lower.contains("too many connections")
        || lower.contains("maximum number of connections")
}

/// Convenient `Result` alias used throughout `imt-net`.
pub type Result<T> = std::result::Result<T, NetError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_limit_alert_shows_clear_error() {
        // Given: the server answers with "Too many simultaneous connections"
        let raw = "no response: code: Some(Alert), info: Some(\"Too many simultaneous connections. (Failure)\")";

        // When: an IMAP login/connect failure is classified
        let err = classify_imap_auth_failure(raw);

        // Then: the user sees a connection-limit message, not "auth error"
        let display = err.to_string();
        assert!(
            display.to_ascii_lowercase().contains("connection limit"),
            "expected connection-limit wording, got: {display}"
        );
        assert!(
            !display.to_ascii_lowercase().contains("auth error"),
            "must not look like auth failure: {display}"
        );
        assert!(matches!(err, NetError::ConnectionLimit(_)));
    }

    #[test]
    fn ordinary_login_failure_stays_auth_error() {
        // Given: a normal authentication rejection
        let raw = "AUTHENTICATIONFAILED Invalid credentials";

        // When: the failure is classified
        let err = classify_imap_auth_failure(raw);

        // Then: it remains an auth error
        assert!(matches!(err, NetError::Auth(_)));
        assert!(err.to_string().contains("auth error"));
    }
}
