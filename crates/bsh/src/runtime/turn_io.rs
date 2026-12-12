//! When a running turn writes, and what one write costs.

use std::time::Duration;

use crate::model::Session;

/// The row size at which the write interval starts growing.
pub(crate) const LARGE_BYTES: usize = 256 * 1024;

/// How often a small in-flight row is written.
pub(crate) const SMALL_EVERY: Duration = Duration::from_secs(1);

/// How often a large in-flight row is written.
pub(crate) const LARGE_EVERY: Duration = Duration::from_secs(5);

/// The size at which an in-flight row is no longer written mid-turn.
pub(crate) const HUGE_BYTES: usize = 2 * 1024 * 1024;

/// The write interval an in-flight row of `bytes` earns.
pub(crate) fn interval(bytes: usize) -> Duration {
    if bytes >= LARGE_BYTES {
        LARGE_EVERY
    } else {
        SMALL_EVERY
    }
}

/// Whether the in-flight row is too large to write mid-turn.
pub(crate) fn too_large(bytes: usize) -> bool {
    bytes >= HUGE_BYTES
}

/// The bytes a write of `base` onward would serialize, without serializing
/// them. Text, images and tool payloads dominate; the rest is bookkeeping.
pub(crate) fn tail_bytes(session: &Session, base: usize) -> usize {
    let start = base.saturating_sub(session.loaded_from);
    session
        .messages
        .get(start..)
        .map(|rows| {
            rows.iter()
                .map(|message| {
                    message.text.len()
                        + message.reasoning.len()
                        + message.images.iter().map(String::len).sum::<usize>()
                        + message
                            .tools
                            .iter()
                            .map(|tool| {
                                tool.args.len() + tool.output.as_deref().map_or(0, str::len)
                            })
                            .sum::<usize>()
                })
                .sum()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The interval scales with the row, so a journal of a few hundred bytes
    /// is written every second and a multi-megabyte one rarely enough that
    /// its serialization never occupies the streaming path for a whole turn.
    #[test]
    fn a_large_row_is_written_less_often() {
        assert_eq!(interval(0), SMALL_EVERY);
        assert_eq!(interval(LARGE_BYTES - 1), SMALL_EVERY);
        assert_eq!(interval(LARGE_BYTES), LARGE_EVERY);
        assert_eq!(interval(HUGE_BYTES - 1), LARGE_EVERY);
        assert!(too_large(HUGE_BYTES));
        assert!(!too_large(HUGE_BYTES - 1));
    }
}
