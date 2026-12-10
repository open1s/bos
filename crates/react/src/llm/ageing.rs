//! Request-time ageing of conversation history (issue #465).
//!
//! A provider request is rebuilt on every step, and the history it carries is
//! the same history every time: a result read twice is sent twice, a listing
//! asked for again is sent again, and the bytes stay in the request for the
//! rest of the conversation even though the newest copy says exactly the same
//! thing. That is the cheapest part of a bloated request to remove, because it
//! changes nothing the model can observe: the newest copy of a repeated result
//! is kept verbatim, and every older copy is replaced by a one-line stub that
//! says where the same output lives.
//!
//! Two rules keep this safe:
//!
//! - **Never break a pairing.** Only the body of a [`LlmMessage::ToolResult`]
//!   is replaced. The message stays, in its place, answering the same
//!   `tool_call_id`, so the call/result relationships a provider validates are
//!   exactly what they were.
//! - **Never guess.** Only a byte-identical duplicate of an earlier result body
//!   is folded, and only when the body is long enough that the stub is a net
//!   saving. Two results that merely look similar are untouched.
//!
//! This module is the deterministic front line, not a summarizer: it makes no
//! model call and reads no clock. [`crate::engine::ReActEngine`] runs it on
//! every step of every turn, so a repeated body is never carried twice; it is
//! idempotent and never grows a request, which is what makes it safe to run
//! unconditionally.

use std::collections::HashMap;

use crate::llm::types::LlmMessage;

/// How much shorter than the stub a body must be before it is left alone.
///
/// The pass folds every duplicate whose body is longer than the stub that
/// replaces it, so it never grows a request. This margin is what stops a
/// borderline body from trading a duplicate for a stub of about the same size.
pub const MIN_FOLD_SAVING: usize = 32;

/// Fold from the first byte: a duplicate body is replaced whenever the stub is
/// shorter than the body it replaces.
///
/// Kept as a named floor for hosts that pass an explicit
/// [`AgeingPolicy::new`] value; the default policy is `0` so that no duplicate
/// body is carried merely because it is short.
pub const MIN_FOLD_BYTES: usize = 0;

/// How much of a repeated body the ageing pass may fold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgeingPolicy {
    /// Shortest body worth replacing with a stub, in bytes.
    ///
    /// A body must ALSO be longer than its stub by [`MIN_FOLD_SAVING`], so the
    /// pass never trades a duplicate for a bigger stub. The default is `0`:
    /// every duplicate that a reference actually shrinks is folded, because a
    /// repeated body is information the request already carries once.
    pub min_fold_bytes: usize,
    /// User turns a skill body may sit unused before it is replaced by a
    /// reference. `0` disables the pass.
    ///
    /// Folding a duplicate loses nothing - the request still carries the same
    /// text. Ageing a skill body DOES lose something the request alone cannot
    /// recover, so it is off by default and the engine turns it on only for a
    /// request that is over its ceiling, where the alternative is a compaction
    /// that would drop more.
    pub idle_skill_turns: usize,
}

impl Default for AgeingPolicy {
    fn default() -> Self {
        Self {
            min_fold_bytes: MIN_FOLD_BYTES,
            idle_skill_turns: 0,
        }
    }
}

impl AgeingPolicy {
    /// A policy that folds duplicates of at least `bytes` bytes.
    pub fn new(bytes: usize) -> Self {
        Self {
            min_fold_bytes: bytes,
            idle_skill_turns: 0,
        }
    }

    /// The same policy, ageing a skill body after `turns` unused user turns.
    pub fn with_idle_skill_turns(mut self, turns: usize) -> Self {
        self.idle_skill_turns = turns;
        self
    }
}

/// What one ageing pass changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgeingReport {
    /// How many older copies were replaced by a stub.
    pub folded: usize,
    /// Tool-result body bytes before the pass.
    pub bytes_before: usize,
    /// Tool-result body bytes after the pass.
    pub bytes_after: usize,
}

impl AgeingReport {
    /// Whether the pass saved anything.
    pub fn changed(&self) -> bool {
        self.bytes_after < self.bytes_before
    }

    /// Bytes the pass removed from the request.
    pub fn saved(&self) -> usize {
        self.bytes_before.saturating_sub(self.bytes_after)
    }
}

/// The body a folded result is replaced with.
///
/// It names the tool and the turn that still carries the output, so the model
/// can tell an elision from an empty result and knows the content is not lost.
/// The text is a function of the tool name and the turn alone, so two runs of
/// the same history produce byte-identical requests.
///
/// The turn number is the turn the copy sat in when the fold ran. A later
/// compaction that condenses the turns before it moves the copy, so the number
/// is a hint and the direction is the fact: the copy is always later in the
/// conversation than the stub naming it, which is what mechanical compaction
/// preserves by condensing from the oldest end.
pub fn duplicate_stub(tool: &str, turn: usize) -> String {
    format!(
        "[duplicate result elided: the output of this {tool} call is byte-identical to the one at turn {turn}, which appears later in this conversation]"
    )
}

/// Replace older byte-identical tool results with a stub naming the newest copy.
///
/// The newest copy of a repeated output is always kept: it is the one the model
/// read most recently and the one a stub points at. A turn number is the count
/// of user messages the copy follows, so it is stable across the retries a
/// provider makes and readable in a transcript.
pub fn fold_duplicate_results(messages: &mut [LlmMessage], policy: &AgeingPolicy) -> AgeingReport {
    let mut report = AgeingReport::default();
    for message in messages.iter() {
        if let LlmMessage::ToolResult { content, .. } = message {
            report.bytes_before += content.len();
        }
    }

    // The newest index that carries each body, keyed by a hash so a long result
    // is never copied to be compared. A hash match is confirmed by comparing
    // the bodies themselves before anything is folded.
    let mut newest: HashMap<u64, usize> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        let LlmMessage::ToolResult { content, .. } = message else {
            continue;
        };
        if content.len() < policy.min_fold_bytes {
            continue;
        }
        newest.insert(hash(content), index);
    }
    if newest.is_empty() {
        return report;
    }

    // A call id resolves to the tool name the stub names: the result alone does
    // not carry it, and "duplicate result" without a tool is not a fact the
    // model can act on.
    let mut tool_of_call: HashMap<&str, &str> = HashMap::new();
    for message in messages.iter() {
        if let LlmMessage::AssistantToolCall {
            tool_call_id, name, ..
        } = message
        {
            tool_of_call.insert(tool_call_id.as_str(), name.as_str());
        }
    }

    // Decide every fold from an immutable view first, so a body is never copied
    // just to be replaced.
    let mut folds: Vec<(usize, String)> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let LlmMessage::ToolResult {
            tool_call_id,
            content,
        } = message
        else {
            continue;
        };
        if content.len() < policy.min_fold_bytes {
            continue;
        }
        let Some(&later) = newest.get(&hash(content)) else {
            continue;
        };
        if later <= index {
            continue;
        }
        // A hash collision must not fold a different result.
        let LlmMessage::ToolResult {
            content: later_content,
            ..
        } = &messages[later]
        else {
            continue;
        };
        if later_content != content {
            continue;
        }
        let tool = tool_of_call
            .get(tool_call_id.as_str())
            .copied()
            .unwrap_or("tool");
        let stub = duplicate_stub(tool, turn_of(messages, later));
        // A stub that is not meaningfully shorter than the body it replaces
        // would grow the request instead of trimming it: the duplicate stays.
        if stub.len() + MIN_FOLD_SAVING >= content.len() {
            continue;
        }
        folds.push((index, stub));
    }

    for (index, stub) in folds {
        if let LlmMessage::ToolResult { content, .. } = &mut messages[index] {
            *content = stub;
            report.folded += 1;
        }
    }

    for message in messages.iter() {
        if let LlmMessage::ToolResult { content, .. } = message {
            report.bytes_after += content.len();
        }
    }
    report
}

/// The tag one skill body is framed by, from the reader's `/name` gesture.
const SKILL_OPEN: &str = "<skill_content";
/// The closing tag of a skill block.
const SKILL_CLOSE: &str = "</skill_content>";
/// The tool that loads a skill's instructions on demand.
const SKILL_LOADER: &str = "load_skill";

/// User turns a skill body may sit unused before it leaves a pressured request.
///
/// The same horizon the tool array uses ([`crate::tool::admission::
/// AGED_TOOL_IDLE_TURNS`]): a skill that has not been touched for eight user
/// turns is not what the conversation is working on, and its body is the largest
/// single block a skill ever adds.
pub const AGED_SKILL_IDLE_TURNS: usize = 8;

/// One skill block found in the history, located in the message that carries it.
struct SkillBlock {
    message: usize,
    /// Which text part of the message, for a multimodal user message.
    part: Option<usize>,
    start: usize,
    end: usize,
    /// The block's own text, which is what a duplicate is a duplicate of.
    body: String,
    name: String,
}

/// Fold skill bodies the history already carries once.
///
/// A reader's `/name` gesture attaches the skill's whole instructions to the
/// message it rides on, and that message stays in the conversation: invoking
/// the same skill again in a later turn sent the identical body a second time,
/// on every step from then on. The body is not information the request lacks -
/// the earlier block says exactly the same thing - so the older block keeps its
/// framing (`<skill_content name="...">`) and its place in the conversation, and
/// its interior becomes a one-line reference to the copy that stays.
///
/// Only a byte-identical block is folded, and only when the reference is
/// shorter than the block it replaces, so the reader's own words are never
/// touched and a short skill costs nothing to keep.
pub fn fold_duplicate_skill_bodies(
    messages: &mut [LlmMessage],
    policy: &AgeingPolicy,
) -> AgeingReport {
    let mut report = AgeingReport::default();
    let blocks = skill_blocks(messages);
    if blocks.is_empty() {
        return report;
    }
    for block in &blocks {
        report.bytes_before += block.body.len();
    }

    // The newest message that carries each identical block.
    let mut newest: HashMap<u64, usize> = HashMap::new();
    for block in &blocks {
        if block.body.len() < policy.min_fold_bytes {
            continue;
        }
        newest.insert(hash(&block.body), block.message);
    }

    let mut folds: Vec<(usize, Option<usize>, usize, usize, String)> = Vec::new();
    for block in &blocks {
        if block.body.len() < policy.min_fold_bytes {
            continue;
        }
        let Some(&later) = newest.get(&hash(&block.body)) else {
            continue;
        };
        if later <= block.message {
            continue;
        }
        let replacement = elided_skill(&block.name, turn_of_carrier(messages, later));
        if replacement.len() + MIN_FOLD_SAVING >= block.body.len() {
            continue;
        }
        folds.push((
            block.message,
            block.part,
            block.start,
            block.end,
            replacement,
        ));
    }

    // Apply back to front so an earlier edit cannot move a later range.
    folds.sort_by(|a, b| b.0.cmp(&a.0).then(b.2.cmp(&a.2)));
    for (message, part, start, end, replacement) in folds {
        let text = message_text_mut(&mut messages[message], part);
        if let Some(text) = text
            && start <= end
            && end <= text.len()
            && text.is_char_boundary(start)
            && text.is_char_boundary(end)
        {
            text.replace_range(start..end, &replacement);
            report.folded += 1;
        }
    }

    for block in &skill_blocks(messages) {
        report.bytes_after += block.body.len();
    }
    report
}

/// Replace skill bodies the conversation stopped using with a reference.
///
/// A `/name` gesture attaches the skill's whole instructions to a message, and
/// that message stays in the conversation for the rest of it. A skill invoked
/// once in turn 3 and never used again is therefore still paid for in turn 30 -
/// usually the largest single block in the request - while the conversation has
/// long moved on. This pass retires it: the block keeps its framing and its
/// place, and its interior becomes one line that names the skill and the way
/// back, [`load_skill`] (or the reader's `/name` gesture).
///
/// Three rules keep it safe:
///
/// - **Off by default.** [`AgeingPolicy::idle_skill_turns`] is `0` unless a
///   caller asks for it, and the engine asks only when the request is over its
///   ceiling. A fold loses nothing; ageing a skill body is information the
///   request then lacks, so it happens where the alternative is worse.
/// - **Idleness is measured from the last use**, a later block of the same
///   skill or a `load_skill` naming it, in USER turns - the conversation's own
///   clock. A turn that spends forty steps inside a skill keeps it.
/// - **The way back is named.** The stub says which skill left and which call
///   restores it, so the model can recover the instructions in one step instead
///   of guessing at them.
pub fn age_idle_skill_bodies(messages: &mut [LlmMessage], policy: &AgeingPolicy) -> AgeingReport {
    let mut report = AgeingReport::default();
    if policy.idle_skill_turns == 0 {
        return report;
    }
    let blocks = skill_blocks(messages);
    if blocks.is_empty() {
        return report;
    }
    for block in &blocks {
        report.bytes_before += block.body.len();
    }

    // The newest use of each skill, by message index: a later block of that
    // skill, or a loader call that names it. A skill with no entry here has no
    // body in the history, so there is nothing to age.
    let mut newest_use: HashMap<&str, usize> = HashMap::new();
    for block in &blocks {
        let slot = newest_use
            .entry(block.name.as_str())
            .or_insert(block.message);
        *slot = (*slot).max(block.message);
    }
    for (index, message) in messages.iter().enumerate() {
        let LlmMessage::AssistantToolCall { name, args, .. } = message else {
            continue;
        };
        if name != SKILL_LOADER {
            continue;
        }
        let Some(skill) = args.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if let Some(slot) = newest_use.get_mut(skill) {
            *slot = (*slot).max(index);
        }
    }

    let now = messages
        .iter()
        .filter(|message| matches!(message, LlmMessage::User { .. }))
        .count()
        .max(1);
    let mut ages: Vec<(usize, Option<usize>, usize, usize, String)> = Vec::new();
    for block in &blocks {
        let Some(used) = newest_use.get(block.name.as_str()).copied() else {
            continue;
        };
        let idle = now.saturating_sub(turn_of_carrier(messages, used));
        if idle < policy.idle_skill_turns {
            continue;
        }
        let replacement = elided_idle_skill(&block.name);
        if replacement.len() + MIN_FOLD_SAVING >= block.body.len() {
            continue;
        }
        ages.push((
            block.message,
            block.part,
            block.start,
            block.end,
            replacement,
        ));
    }

    // Apply back to front so an earlier edit cannot move a later range.
    ages.sort_by(|a, b| b.0.cmp(&a.0).then(b.2.cmp(&a.2)));
    for (message, part, start, end, replacement) in ages {
        let text = message_text_mut(&mut messages[message], part);
        if let Some(text) = text
            && start <= end
            && end <= text.len()
            && text.is_char_boundary(start)
            && text.is_char_boundary(end)
        {
            text.replace_range(start..end, &replacement);
            report.folded += 1;
        }
    }

    for block in &skill_blocks(messages) {
        report.bytes_after += block.body.len();
    }
    report
}

/// The block that replaces an aged skill body: same framing, a way back.
fn elided_idle_skill(name: &str) -> String {
    format!(
        "{SKILL_OPEN} name=\"{name}\">\n[skill instructions aged out of this request: no use of this skill for a while. Call {SKILL_LOADER} with name \"{name}\" to load them again.]\n{SKILL_CLOSE}"
    )
}

/// Every skill block in the history, in message order.
fn skill_blocks(messages: &[LlmMessage]) -> Vec<SkillBlock> {
    let mut blocks = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        if let Some(Some(text)) = message_text(message, None) {
            scan_skill_blocks(message_index, None, text, &mut blocks);
        }
        if let Some(parts) = message_part_texts(message) {
            for (part, text) in parts {
                scan_skill_blocks(message_index, Some(part), text, &mut blocks);
            }
        }
    }
    blocks
}

/// The blocks one text region carries.
fn scan_skill_blocks(message: usize, part: Option<usize>, text: &str, out: &mut Vec<SkillBlock>) {
    let mut from = 0;
    while let Some(offset) = text[from..].find(SKILL_OPEN) {
        let start = from + offset;
        let Some(close) = text[start..].find(SKILL_CLOSE) else {
            return;
        };
        let end = start + close + SKILL_CLOSE.len();
        let body = &text[start..end];
        let name = body
            .split_once("name=\"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(name, _)| name.to_string())
            .unwrap_or_else(|| "skill".to_string());
        out.push(SkillBlock {
            message,
            part,
            start,
            end,
            body: body.to_string(),
            name,
        });
        from = end;
    }
}

/// The text of a message, or of one of its parts.
fn message_text<'a>(message: &'a LlmMessage, part: Option<usize>) -> Option<Option<&'a str>> {
    match (message, part) {
        (LlmMessage::System { content }, None) => Some(Some(content.as_str())),
        (LlmMessage::Developer { content }, None) => Some(Some(content.as_str())),
        (LlmMessage::User { content }, None) => Some(match content {
            crate::llm::types::Content::Text(text) => Some(text.as_str()),
            crate::llm::types::Content::Parts(_) => None,
        }),
        (LlmMessage::User { content }, Some(index)) => Some(match content {
            crate::llm::types::Content::Text(_) => None,
            crate::llm::types::Content::Parts(parts) => match parts.get(index) {
                Some(crate::llm::types::ContentPart::Text { text }) => Some(text.as_str()),
                _ => None,
            },
        }),
        _ => None,
    }
}

/// The indices of a user message's text parts, when it has any.
fn message_part_texts(message: &LlmMessage) -> Option<Vec<(usize, &str)>> {
    let LlmMessage::User { content } = message else {
        return None;
    };
    let crate::llm::types::Content::Parts(parts) = content else {
        return None;
    };
    Some(
        parts
            .iter()
            .enumerate()
            .filter_map(|(index, part)| match part {
                crate::llm::types::ContentPart::Text { text } => Some((index, text.as_str())),
                _ => None,
            })
            .collect(),
    )
}

/// The text a replacement is written back into.
fn message_text_mut<'a>(
    message: &'a mut LlmMessage,
    part: Option<usize>,
) -> Option<&'a mut String> {
    match (message, part) {
        (LlmMessage::System { content }, None) => Some(content),
        (LlmMessage::Developer { content }, None) => Some(content),
        (LlmMessage::User { content }, None) => match content {
            crate::llm::types::Content::Text(text) => Some(text),
            crate::llm::types::Content::Parts(_) => None,
        },
        (LlmMessage::User { content }, Some(index)) => match content {
            crate::llm::types::Content::Text(_) => None,
            crate::llm::types::Content::Parts(parts) => match parts.get_mut(index) {
                Some(crate::llm::types::ContentPart::Text { text }) => Some(text),
                _ => None,
            },
        },
        _ => None,
    }
}

/// The block that replaces a folded skill body: same framing, no second copy.
fn elided_skill(name: &str, turn: usize) -> String {
    format!(
        "{SKILL_OPEN} name=\"{name}\">\n[skill instructions elided: identical to the {SKILL_OPEN} name=\"{name}\"> block at turn {turn}, which appears later in this conversation]\n{SKILL_CLOSE}"
    )
}

/// The turn a message belongs to: the number of user messages it follows, which
/// is the number of the turn it sits in.
///
/// A result always follows the user message that started its turn, so the first
/// turn is 1 and the second is 2 - the number a reader counts, and the one the
/// stub quotes. A message before any user message (a replayed prologue) is
/// reported as turn 1 rather than turn 0.
fn turn_of(messages: &[LlmMessage], index: usize) -> usize {
    messages[..index]
        .iter()
        .filter(|message| matches!(message, LlmMessage::User { .. }))
        .count()
        .max(1)
}

/// The turn a message carries, counting the message itself when it is a user
/// message: a skill block rides the turn it was invoked in, where a result
/// follows the user message that opened its turn.
fn turn_of_carrier(messages: &[LlmMessage], index: usize) -> usize {
    messages[..=index]
        .iter()
        .filter(|message| matches!(message, LlmMessage::User { .. }))
        .count()
        .max(1)
}

/// A stable, cheap digest of one result body.
///
/// The standard hasher with fixed keys is enough here: this is a bucket for a
/// comparison that still checks the bytes, not a value anyone persists.
fn hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::Content;

    fn call(id: &str, name: &str) -> LlmMessage {
        LlmMessage::AssistantToolCall {
            tool_call_id: id.to_string(),
            name: name.to_string(),
            args: serde_json::json!({}),
        }
    }

    fn result(id: &str, content: &str) -> LlmMessage {
        LlmMessage::ToolResult {
            tool_call_id: id.to_string(),
            content: content.to_string(),
        }
    }

    fn user(text: &str) -> LlmMessage {
        LlmMessage::User {
            content: Content::text(text),
        }
    }

    /// A body long enough that its stub is a real saving.
    fn body(line: &str) -> String {
        format!("{line}\n{}", "x".repeat(600))
    }

    /// `LlmMessage` carries no `PartialEq` (it is a wire shape, not a value),
    /// so the tests compare its debug form, which is exact.
    fn same_as(left: &LlmMessage, right: &LlmMessage) -> bool {
        format!("{left:?}") == format!("{right:?}")
    }

    /// Whether two histories are message-for-message identical.
    fn identical(left: &[LlmMessage], right: &[LlmMessage]) -> bool {
        left.len() == right.len() && left.iter().zip(right).all(|(l, r)| same_as(l, r))
    }

    /// The older copy of a repeated output leaves the request; the newest one
    /// stays verbatim, and the stub says where it is.
    #[test]
    fn an_older_duplicate_is_folded_and_the_newest_is_kept() {
        let same = body("src/lib.rs");
        let mut messages = vec![
            user("read it"),
            call("a", "read_file"),
            result("a", &same),
            user("read it again"),
            call("b", "read_file"),
            result("b", &same),
        ];
        let report = fold_duplicate_results(&mut messages, &AgeingPolicy::default());
        assert_eq!(report.folded, 1, "one older copy folded");
        assert!(report.changed());
        assert!(report.saved() > 0, "a fold must save bytes");
        match &messages[2] {
            LlmMessage::ToolResult { content, .. } => {
                assert!(content.contains("duplicate result elided"), "{content}");
                assert!(content.contains("read_file"), "names the tool: {content}");
                assert!(content.contains("turn 2"), "names the copy: {content}");
            }
            other => panic!("the result stays a result: {other:?}"),
        }
        assert!(
            same_as(&messages[5], &result("b", &same)),
            "the newest copy is intact"
        );
    }

    /// Every message keeps its place and its pairing, so a provider's
    /// call/result validation sees the same shape it did before.
    #[test]
    fn folding_keeps_every_message_and_its_pairing() {
        let same = body("listing");
        let before = vec![
            user("go"),
            call("a", "list_dir"),
            result("a", &same),
            user("again"),
            call("b", "list_dir"),
            result("b", &same),
        ];
        let mut messages = before.clone();
        fold_duplicate_results(&mut messages, &AgeingPolicy::default());
        assert_eq!(messages.len(), before.len(), "nothing is removed");
        for (index, message) in messages.iter().enumerate() {
            match message {
                LlmMessage::ToolResult { tool_call_id, .. } => {
                    let LlmMessage::ToolResult {
                        tool_call_id: was, ..
                    } = &before[index]
                    else {
                        panic!("a result stayed a result at {index}");
                    };
                    assert_eq!(tool_call_id, was, "the call id is untouched");
                }
                other => assert!(
                    same_as(other, &before[index]),
                    "message {index} changed shape"
                ),
            }
        }
    }

    /// A unique result is never touched, and short duplicates stay as they are:
    /// their stub would cost what it saves.
    #[test]
    fn unique_and_short_results_are_left_alone() {
        let unique = body("only once");
        let short = "ok".to_string();
        let mut messages = vec![
            user("go"),
            call("a", "bash"),
            result("a", &unique),
            call("b", "echo"),
            result("b", &short),
            user("again"),
            call("c", "bash"),
            result("c", &short),
        ];
        let before = messages.clone();
        let report = fold_duplicate_results(&mut messages, &AgeingPolicy::default());
        assert_eq!(report.folded, 0);
        assert!(!report.changed());
        assert!(identical(&messages, &before), "nothing was rewritten");
    }

    /// Three copies fold to one: the pass keeps the newest and folds both
    /// older ones, which is the case a repeated re-read actually produces.
    #[test]
    fn three_copies_fold_to_the_newest_one() {
        let same = body("contents");
        let mut messages = vec![
            user("one"),
            call("a", "read_file"),
            result("a", &same),
            user("two"),
            call("b", "read_file"),
            result("b", &same),
            user("three"),
            call("c", "read_file"),
            result("c", &same),
        ];
        let report = fold_duplicate_results(&mut messages, &AgeingPolicy::default());
        assert_eq!(report.folded, 2);
        assert!(
            same_as(&messages[8], &result("c", &same)),
            "the newest copy is intact"
        );
        for index in [2, 5] {
            match &messages[index] {
                LlmMessage::ToolResult { content, .. } => {
                    assert!(content.contains("turn 3"), "{content}")
                }
                other => panic!("{other:?}"),
            }
        }
    }

    /// One `/name` skill block, framed the way the send path renders it.
    fn skill_block(name: &str, body: &str) -> String {
        format!(
            "<skill_content name=\"{name}\">\n<skill_resources>\nBase directory for this skill: /tmp/s\n</skill_resources>\n\n<skill_instructions>\n{body}\n</skill_instructions>\n</skill_content>"
        )
    }

    /// The same skill invoked in two turns: the older block keeps its framing
    /// and its place, and refers to the copy that stays. The reader's own words
    /// in that message are untouched.
    #[test]
    fn a_skill_body_the_history_carries_once_is_folded() {
        let body = "x".repeat(600);
        let block = skill_block("deploy", &body);
        let mut messages = vec![
            user(&format!("{block}\n\n---\n\ndeploy it")),
            user("again"),
            user(&format!("/deploy please")),
            user(&format!("{block}\n\n---\n\nredeploy it")),
        ];
        let report = fold_duplicate_skill_bodies(&mut messages, &AgeingPolicy::default());
        assert_eq!(report.folded, 1, "the older invocation is folded");
        assert!(report.saved() > 0);
        let first = match &messages[0] {
            LlmMessage::User { content } => content.as_text().expect("text").to_string(),
            other => panic!("{other:?}"),
        };
        assert!(first.contains("<skill_content name=\"deploy\">"), "{first}");
        assert!(first.contains("</skill_content>"), "framing kept: {first}");
        assert!(
            first.contains("duplicate") || first.contains("elided"),
            "{first}"
        );
        assert!(first.contains("turn 4"), "names the copy: {first}");
        assert!(first.contains("deploy it"), "reader words kept: {first}");
        let newest = match &messages[3] {
            LlmMessage::User { content } => content.as_text().expect("text").to_string(),
            other => panic!("{other:?}"),
        };
        assert!(newest.contains(&body), "the newest copy is intact");
    }

    /// One invocation, or two different skills, change nothing.
    #[test]
    fn a_single_skill_body_is_left_alone() {
        let body = "y".repeat(600);
        let mut messages = vec![
            user(&skill_block("deploy", &body)),
            user(&skill_block("review", &body)),
        ];
        let before = messages.clone();
        let report = fold_duplicate_skill_bodies(&mut messages, &AgeingPolicy::default());
        assert_eq!(report.folded, 0);
        assert!(identical(&messages, &before));
    }

    /// The skill pass is idempotent, like the result pass.
    #[test]
    fn folding_a_skill_twice_changes_nothing() {
        let body = "z".repeat(600);
        let block = skill_block("deploy", &body);
        let mut messages = vec![user(&block), user("x"), user(&block)];
        fold_duplicate_skill_bodies(&mut messages, &AgeingPolicy::default());
        let once = messages.clone();
        let report = fold_duplicate_skill_bodies(&mut messages, &AgeingPolicy::default());
        assert_eq!(report.folded, 0);
        assert!(identical(&messages, &once));
    }

    // ---------------------------------------------------------------------
    // Skill ageing (issue #465): the body a conversation stopped using leaves
    // a pressured request, and names the way back.
    // ---------------------------------------------------------------------

    fn text_of(message: &LlmMessage) -> String {
        match message {
            LlmMessage::User { content } => content.as_text().unwrap_or_default().to_string(),
            other => panic!("{other:?}"),
        }
    }

    /// A skill invoked long ago and never used since leaves the request; the
    /// block keeps its framing and names `load_skill` as the way back.
    #[test]
    fn an_idle_skill_body_is_aged_out() {
        let body = "w".repeat(600);
        let mut messages = vec![user(&skill_block("deploy", &body))];
        for turn in 0..AGED_SKILL_IDLE_TURNS {
            messages.push(user(&format!("unrelated work {turn}")));
        }
        let policy = AgeingPolicy::default().with_idle_skill_turns(AGED_SKILL_IDLE_TURNS);
        let report = age_idle_skill_bodies(&mut messages, &policy);

        assert_eq!(report.folded, 1, "the idle body is aged");
        assert!(report.saved() > 0);
        let first = text_of(&messages[0]);
        assert!(first.contains("<skill_content name=\"deploy\">"), "{first}");
        assert!(first.contains("</skill_content>"), "framing kept: {first}");
        assert!(first.contains("load_skill"), "names the way back: {first}");
        assert!(!first.contains(&body), "the body is gone: {first}");
    }

    /// The horizon is measured from the last USE, and a `load_skill` naming the
    /// skill is a use: the body stays.
    #[test]
    fn a_skill_loaded_inside_the_horizon_stays() {
        let body = "v".repeat(600);
        let mut messages = vec![user(&skill_block("deploy", &body))];
        for turn in 0..AGED_SKILL_IDLE_TURNS {
            messages.push(user(&format!("work {turn}")));
        }
        messages.push(LlmMessage::AssistantToolCall {
            tool_call_id: "load".to_string(),
            name: SKILL_LOADER.to_string(),
            args: serde_json::json!({"name": "deploy"}),
        });
        let before = messages.clone();
        let policy = AgeingPolicy::default().with_idle_skill_turns(AGED_SKILL_IDLE_TURNS);
        let report = age_idle_skill_bodies(&mut messages, &policy);

        assert_eq!(report.folded, 0, "the skill is in use");
        assert!(identical(&messages, &before));
    }

    /// Only a turn boundary ages a skill: a turn that works inside it - however
    /// many steps - keeps it, which is what makes the clock the conversation's
    /// and not the loop's.
    #[test]
    fn a_turn_of_work_inside_the_skill_keeps_it() {
        let body = "u".repeat(600);
        let mut messages = vec![user(&skill_block("deploy", &body)), user("go")];
        for index in 0..40 {
            messages.push(call(&format!("s{index}"), "bash"));
            messages.push(result(&format!("s{index}"), "ok"));
        }
        let before = messages.clone();
        let policy = AgeingPolicy::default().with_idle_skill_turns(AGED_SKILL_IDLE_TURNS);
        let report = age_idle_skill_bodies(&mut messages, &policy);

        assert_eq!(report.folded, 0);
        assert!(identical(&messages, &before));
    }

    /// The pass is off unless a caller asks for it, which is what keeps the
    /// unconditional per-step fold from dropping a skill a task is following.
    #[test]
    fn skill_ageing_is_off_by_default() {
        let body = "t".repeat(600);
        let mut messages = vec![user(&skill_block("deploy", &body))];
        for turn in 0..(AGED_SKILL_IDLE_TURNS * 2) {
            messages.push(user(&format!("work {turn}")));
        }
        let before = messages.clone();
        let report = age_idle_skill_bodies(&mut messages, &AgeingPolicy::default());

        assert_eq!(report.folded, 0, "no policy, no ageing");
        assert!(identical(&messages, &before));
    }

    /// The pass is idempotent: running it again on its own output changes
    /// nothing, so a step that runs the check twice does not rewrite the stub.
    #[test]
    fn a_second_pass_changes_nothing() {
        let same = body("contents");
        let mut messages = vec![
            user("one"),
            call("a", "read_file"),
            result("a", &same),
            user("two"),
            call("b", "read_file"),
            result("b", &same),
        ];
        fold_duplicate_results(&mut messages, &AgeingPolicy::default());
        let once = messages.clone();
        let report = fold_duplicate_results(&mut messages, &AgeingPolicy::default());
        assert_eq!(report.folded, 0);
        assert!(identical(&messages, &once), "a second pass changes nothing");
    }
}
