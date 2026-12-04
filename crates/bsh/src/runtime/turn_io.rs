//! When a running turn writes, and what one write costs.
//!
//! A turn's newest rows live in memory while it runs: the answer it is still
//! streaming, the tool results that just landed. Writing them mid-turn is what
//! keeps a long turn durable instead of waiting for its end, and the price of
//! the write is the ROW's size - the write replaces the row the log ends on,
//! so it serializes that row. The cadence is therefore a function of the
//! bytes: a small row is written every second, a large one rarely, and one
//! too large to rewrite is left to the terminal save, because serializing it
//! on the event path is the hang, not a safety net.
//!
//! Both interfaces share this policy: the window commits its streamed deltas
//! to the row and flushes the log, and the terminal does the same when a tool
//! call it ran lands on the row. Both write the same shape - a replaced row in
//! the log, or the journal beside it when that write cannot land - so they
//! cannot disagree about how much a running turn writes. The numbers were
//! measured before that write reached the log, on the terminal's journal (a
//! 7.5 MB in-flight row put 1374 of 1374 main-thread samples inside
//! `checkpoint_turn`); a log flush serializes the same row, so the cadence
//! holds for either side.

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
