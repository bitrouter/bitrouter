//! Bounded JSON serialization and SSE framing, without protocol conversion.

use serde::Serialize;

/// Default maximum encoded JSON response size.
pub const DEFAULT_JSON_LIMIT: usize = bitrouter_ai::conversion::wire::DEFAULT_JSON_LIMIT;
/// Default maximum encoded SSE frame size.
pub const DEFAULT_EVENT_LIMIT: usize = bitrouter_ai::conversion::wire::DEFAULT_EVENT_LIMIT;

/// Encoding failed before a complete output was available.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The selected encoded-byte bound was exceeded.
    #[error("encoded output exceeds its byte limit")]
    Limit,
    /// A field could introduce another SSE field or invalid event ID.
    #[error("invalid SSE field")]
    InvalidField,
    /// Payload serialization failed; payload details are deliberately absent.
    #[error("payload serialization failed")]
    Serialization,
    /// Memory could not be reserved within the selected bound.
    #[error("output allocation failed")]
    Allocation,
}

/// Serialize with the shared protocol implementation.
///
/// # Errors
/// Returns a bound/allocation error or a redacted serialization failure.
pub fn json<T: Serialize + ?Sized>(value: &T, limit: usize) -> Result<Vec<u8>, Error> {
    bitrouter_ai::conversion::wire::json(value, limit).map_err(Into::into)
}

/// Borrowed SSE framing. Data is already serialized; no payload conversion occurs.
pub enum Frame<'a> {
    /// A data event with optional event name and event ID.
    Event {
        /// Event name, excluding CR/LF and NUL.
        event: Option<&'a str>,
        /// Event ID; an empty ID explicitly resets the receiver's ID.
        id: Option<&'a str>,
        /// UTF-8 data; lines are independently prefixed with `data:`.
        data: &'a str,
    },
    /// A keepalive/comment with no execution meaning.
    Comment(&'a str),
}

impl Frame<'_> {
    /// Encode using the shared protocol implementation.
    ///
    /// # Errors
    /// Rejects field injection, excess output and failed allocations.
    pub fn encode(&self, limit: usize) -> Result<String, Error> {
        let frame = match self {
            Self::Event { event, id, data } => bitrouter_ai::conversion::wire::Frame::Event {
                event: *event,
                id: *id,
                data,
            },
            Self::Comment(text) => bitrouter_ai::conversion::wire::Frame::Comment(text),
        };
        frame.encode(limit).map_err(Into::into)
    }
}

impl From<bitrouter_ai::conversion::wire::Error> for Error {
    fn from(error: bitrouter_ai::conversion::wire::Error) -> Self {
        match error {
            bitrouter_ai::conversion::wire::Error::Limit => Self::Limit,
            bitrouter_ai::conversion::wire::Error::InvalidField => Self::InvalidField,
            bitrouter_ai::conversion::wire::Error::Serialization => Self::Serialization,
            bitrouter_ai::conversion::wire::Error::Allocation => Self::Allocation,
        }
    }
}
