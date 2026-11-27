//! The context-pressure trigger shared by the window and the Host.
//!
//! The reference condenses an over-threshold request before the turn streams.
//! Both interfaces price the same request and decide at the same ceiling; the
//! model call itself stays in the interface's executor.

use crate::model::{ChatMessage, ContextBreakdown};
use crate::settings::CODING_MAX_TOKENS;

/// Fraction of the context budget retained verbatim after an automatic fold.
pub(crate) const RETAIN_RATIO: f64 = 0.16;

/// The retain budget one turn should pass to `compact_now`, if it is over the
/// pressure ceiling.
pub(crate) fn auto_retain(
    system_prompt_chars: usize,
    tools_schema_chars: usize,
    transcript: &[ChatMessage],
    appended: &[ChatMessage],
    budget: usize,
    max_tokens: Option<u32>,
) -> Option<usize> {
    if budget == 0 {
        return None;
    }
    let priced = ContextBreakdown::price(system_prompt_chars, tools_schema_chars, transcript);
    let appended = ContextBreakdown::price(system_prompt_chars, 0, appended).messages;
    let output_reserve = max_tokens
        .map(|tokens| tokens as usize)
        .unwrap_or(CODING_MAX_TOKENS as usize);
    let ceiling = budget
        .saturating_sub(output_reserve.saturating_add(1_024))
        .min(budget / 5 * 4)
        .max(1);
    if priced.total() + appended < ceiling as u64 {
        return None;
    }
    Some((budget as f64 * RETAIN_RATIO) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_request_does_not_trigger_a_fold() {
        let transcript = [ChatMessage::user("hello")];
        assert_eq!(
            auto_retain(10, 10, &transcript, &[], 16_000, Some(4_000)),
            None
        );
    }

    #[test]
    fn a_request_past_the_reserved_ceiling_retains_the_ratio() {
        let transcript = [ChatMessage::user("x".repeat(80_000))];
        let retain = auto_retain(0, 0, &transcript, &[], 16_000, Some(4_000));
        assert_eq!(retain, Some((16_000.0 * RETAIN_RATIO) as usize));
    }
}
