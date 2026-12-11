//! Errors raised by the wire codec.
//!
//! A malformed client packet is a protocol error, not a SQL error: it is
//! surfaced to the session loop, which closes the connection. SQL errors the
//! *engine* raises travel as [`noelle_types`] values in a `DONE_ERROR` token
//! instead.

/// Convenience alias for codec results.
pub type Result<T> = std::result::Result<T, TdsError>;

#[derive(Debug, thiserror::Error)]
pub enum TdsError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("malformed {context}: {detail}")]
    Malformed {
        context: &'static str,
        detail: String,
    },

    #[error("unsupported TDS feature: {feature}")]
    Unsupported { feature: &'static str },

    #[error("client closed the connection")]
    Closed,
}

impl TdsError {
    pub(crate) fn malformed(context: &'static str, detail: impl Into<String>) -> Self {
        Self::Malformed {
            context,
            detail: detail.into(),
        }
    }
}
