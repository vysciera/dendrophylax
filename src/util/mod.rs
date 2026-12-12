//! Small helpers kept in-tree instead of pulling crates for them.

pub mod aead;
pub mod sha256;

use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch. All Dendrophylax timestamps use this unit.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A random 24-hex-digit token (96 bits), used in identifiers.
pub fn token24() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..24].to_string()
}

/// A time-ordered 32-hex-digit token: identifiers built from it sort by creation time.
pub fn ordered_token() -> String {
    uuid::Uuid::now_v7().simple().to_string()
}

/// Truncates `value` to at most `max` bytes on a character boundary.
pub fn truncate(value: &str, max: usize) -> &str {
    if value.len() <= max {
        return value;
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}
