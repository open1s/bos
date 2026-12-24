//! The context-pressure trigger shared by the window and the Host.

use crate::model::{ChatMessage, ContextBreakdown};
use crate::settings::CODING_MAX_TOKENS;

/// Fraction of the context budget retained verbatim after an automatic fold.
pub(crate) const RETAIN_RATIO: f64 = 0.16;

/// The prompt-token ceiling that starts an automatic fold, or none while
/// automatic compaction is off. One rule for the pre-turn gate and the
/// engine's mid-turn floor, so both fold at the same pressure.
pub(crate) fn trigger_ceiling(
    budget: usize,
    max_tokens: Option<u32>,
    threshold: Option<usize>,
) -> Option<usize> {
    let output_reserve = max_tokens
        .map(|tokens| tokens as usize)
        .unwrap_or(CODING_MAX_TOKENS as usize);
    // What the window leaves the prompt: room for the answer and one message of
    // overhead, and never more than four fifths of the window.
    let window_ceiling = budget
        .saturating_sub(output_reserve.saturating_add(1_024))
        .min(budget / 5 * 4);
    match threshold.filter(|value| *value > 0) {
        // A model's own threshold starts the fold, clamped to what its window
        // can prompt so the request the fold produces still has room for its
        // answer.
        Some(threshold) => Some(match budget {
            0 => threshold,
            _ => threshold.min(window_ceiling).max(1),
        }),
        None => (budget > 0).then(|| window_ceiling.max(1)),
    }
}

/// The retain budget one turn should pass to `compact_now`, if it is over the
/// pressure ceiling.
pub(crate) fn auto_retain(
    system_prompt_chars: usize,
    tools_schema_chars: usize,
    transcript: &[ChatMessage],
    appended: &[ChatMessage],
    budget: usize,
    max_tokens: Option<u32>,
    threshold: Option<usize>,
) -> Option<usize> {
    let ceiling = trigger_ceiling(budget, max_tokens, threshold)?;
    let priced = ContextBreakdown::price(system_prompt_chars, tools_schema_chars, transcript);
    let appended = ContextBreakdown::price(system_prompt_chars, 0, appended).messages;
    if priced.total() + appended < ceiling as u64 {
        return None;
    }
    // A tail larger than the trigger would fold again on the very next turn,
    // so it takes at most half of it.
    let base = if budget > 0 { budget } else { ceiling };
    let retain = (base as f64 * RETAIN_RATIO) as usize;
    Some(retain.min(ceiling / 2).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_request_does_not_trigger_a_fold() {
        let transcript = [ChatMessage::user("hello")];
        assert_eq!(
            auto_retain(10, 10, &transcript, &[], 16_000, Some(4_000), None),
            None
        );
    }

    #[test]
    fn a_request_past_the_reserved_ceiling_retains_the_ratio() {
        let transcript = [ChatMessage::user("x".repeat(80_000))];
        let retain = auto_retain(0, 0, &transcript, &[], 16_000, Some(4_000), None);
        assert_eq!(retain, Some((16_000.0 * RETAIN_RATIO) as usize));
    }

    /// The model's own threshold is the trigger, and the tail it keeps stays
    /// well under it so the next turn does not fold what it just kept.
    #[test]
    fn a_declared_threshold_starts_the_fold_and_bounds_the_tail() {
        // 80_000 characters price at ~20_000 tokens.
        let transcript = [ChatMessage::user("x".repeat(80_000))];
        assert_eq!(
            auto_retain(0, 0, &transcript, &[], 200_000, Some(8_000), Some(60_000)),
            None,
            "a request under the declared threshold is left alone"
        );
        let retain = auto_retain(0, 0, &transcript, &[], 200_000, Some(8_000), Some(20_000));
        assert_eq!(
            retain,
            Some(10_000),
            "the trigger is the declared 20_000, not four fifths of the window"
        );
        assert!(retain.expect("a fold") < 20_000, "the tail fits the trigger");
    }

    /// A threshold no window could prompt is clamped to the window's own
    /// ceiling, so the fold's request still has room for its answer.
    #[test]
    fn a_threshold_past_the_window_is_clamped_to_it() {
        let transcript = [ChatMessage::user("x".repeat(80_000))];
        assert_eq!(
            auto_retain(0, 0, &transcript, &[], 16_000, Some(4_000), Some(500_000)),
            auto_retain(0, 0, &transcript, &[], 16_000, Some(4_000), None),
        );
    }
}
