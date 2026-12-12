//! Wall-clock helpers shared by the store, the runtime and both interfaces.

use std::time::{SystemTime, UNIX_EPOCH};

/// Unix seconds, the unit a session document uses.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Unix milliseconds, the unit a tool call's start time uses.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}
