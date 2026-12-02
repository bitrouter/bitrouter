//! Retained protocol names for historical route and receipt validation.

/// Protocol tag retained in historic receipt and route data.
pub const PROTOCOL: &str = "generate_content";
/// Historic paired upstream marker. New sends refuse it.
pub const BRIDGE_PROTOCOL: &str = "ordered_generate_content";
/// Upper bound for decoding outbound GenerateContent JSON.
pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
