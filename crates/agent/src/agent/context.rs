//! ReAct session and context implementations plus the message accumulator.

use crate::agent::hooks::HookRegistry;
use crate::agent::plugin::PluginRegistry;
use react::engine::ReactError;
use react::llm::types::{ReactContext, ReactSession};
use react::llm::{
    Content, ContentPart, Instruction, LlmMessage as Message, LlmRequest as ReactLlmRequest,
    LlmResponse as ReactLlmResponse, LlmTool, Rule, Skill,
};
use react::runtime::app::ReActApp;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Whether every tool call opened before `cut` is answered before it.
///
/// Compaction must never cut between an assistant tool call and its result: a
/// request whose history opens on an unanswered call is rejected by the
/// provider, and one that ends on a call whose result was folded away asks for
/// work it can never see the answer to. A cut is balanced when the calls opened
/// strictly before it are exactly the results seen strictly before it, which is
/// what the id-linked form below decides.
///
/// An orphan result - one whose call is not in the history - is treated as
/// balanced rather than corrupt: the transport may be reading a window that
/// starts mid-turn, and refusing to compact would be worse than a cut that
/// keeps the window consistent.
pub fn cut_is_balanced(messages: &[Message], cut: usize) -> bool {
    let cut = cut.min(messages.len());
    // A cut must not split one assistant response's reasoning from the text and
    // tool calls it introduced. Anthropic signs a thinking block for the
    // tool_use that follows it; dropping the block while keeping the call
    // produces an invalid replay of that turn.
    let mut group_start = cut;
    while group_start > 0 {
        match &messages[group_start - 1] {
            Message::Assistant { .. } | Message::AssistantReasoning { .. } => group_start -= 1,
            _ => break,
        }
    }
    if cut > group_start
        && messages[group_start..cut]
            .iter()
            .any(|message| matches!(message, Message::AssistantReasoning { .. }))
    {
        return false;
    }
    let mut open: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for message in &messages[..cut] {
        match message {
            Message::AssistantToolCall { tool_call_id, .. } => {
                open.insert(tool_call_id.as_str());
            }
            Message::ToolResult { tool_call_id, .. } => {
                open.remove(tool_call_id.as_str());
            }
            _ => {}
        }
    }
    open.is_empty()
}

/// The surface position the model cannot lose: a system prompt leading the
/// history.
///
/// The contract never shadows a `system/message` at surface node 0, because
/// folding the system prompt into a summary would drop the instructions the
/// whole session runs under. A later system message is ordinary history and may
/// be folded like anything else.
pub fn system_head_len(messages: &[Message]) -> usize {
    usize::from(matches!(messages.first(), Some(Message::System { .. })))
}

/// What one on-demand compaction did.
///
/// The counts are what the command reports, so the reader sees the same shape
/// the compaction contract describes: how many history items the checkpoint
/// replaced and how many tokens the session shed.
#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    /// Messages the checkpoint replaced.
    pub replaced: usize,
    /// Estimated tokens in the replaced span.
    pub before_tokens: usize,
    /// Estimated tokens in the session after the checkpoint was installed.
    pub after_tokens: usize,
    /// The installed checkpoint text, unframed: the model-written summary
    /// with the span's carried user requests ahead of it.
    pub summary: String,
    /// The recoverable checkpoint record, when it was archived (issue #413).
    pub checkpoint: Option<Checkpoint>,
}

impl CompactionOutcome {
    /// Tokens this compaction freed, saturating at zero.
    pub fn freed_tokens(&self) -> usize {
        self.before_tokens.saturating_sub(self.after_tokens)
    }
}

/// Why one compaction attempt did not land.
///
/// The variants exist so a caller can report the REAL cause instead of one
/// generic sentence: a provider failure carries the provider's own text, an
/// empty answer is not a shrink-gate refusal, and a summary that would grow the
/// context names both token counts. The display strings keep the wording the
/// older string errors used, because callers and tests already read them.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CompactionFailure {
    /// The summarizer request itself failed.
    ///
    /// `detail` is the provider's message verbatim. `over_window` is set when
    /// that message names a context/token limit, so the UI can say the request
    /// was too large rather than calling it a useless summary.
    #[error("compaction request failed: {detail}")]
    Provider {
        /// The provider's own error text.
        detail: String,
        /// Whether the error names a context-window or token-limit overflow.
        over_window: bool,
    },
    /// The provider rejected the request for a missing API key.
    #[error("compaction request failed: {detail}")]
    MissingCredential {
        /// The provider's own error text.
        detail: String,
    },
    /// The summarizer answered with no text at all.
    #[error("summarization produced no text summary content")]
    EmptySummary,
    /// The framed checkpoint is not smaller than the span it would shadow.
    #[error("summary is not smaller than the shadowed content ({framed_tokens} >= {span_tokens})")]
    NotSmaller {
        /// Estimated tokens in the framed checkpoint.
        framed_tokens: usize,
        /// Estimated tokens in the span it would replace.
        span_tokens: usize,
    },
    /// The summary failed the semantic gate (missing sections, an empty
    /// required section, or a dropped explicit constraint). The history was
    /// left untouched.
    #[error("checkpoint rejected: {reason}")]
    IncompleteCheckpoint {
        /// The actionable reason shown to the reader/model.
        reason: String,
    },
    /// The summary cannot be proven semantically equivalent to the source
    /// (conditions, quantities or structure do not line up). The history was
    /// left untouched.
    #[error("checkpoint inconclusive: {reason}")]
    InconclusiveCheckpoint {
        /// The actionable reason shown to the reader/model.
        reason: String,
    },
}

impl CompactionFailure {
    /// Classify one failed summarizer request.
    ///
    /// The whole provider text is preserved; only the CATEGORY is derived.
    pub fn from_llm_error(error: &react::llm::LlmError) -> Self {
        let detail = error.to_string();
        match error {
            react::llm::LlmError::ApiKeyMissing => CompactionFailure::MissingCredential { detail },
            react::llm::LlmError::Http(_)
            | react::llm::LlmError::Other(_)
            | react::llm::LlmError::Parse(_)
            | react::llm::LlmError::Timeout
            | react::llm::LlmError::RateLimited => CompactionFailure::Provider {
                over_window: looks_like_context_overflow(&detail),
                detail,
            },
        }
    }
}

/// Whether a provider message names a context-window or token-limit overflow.
///
/// Providers word this differently (`context length`, `maximum context`,
/// `too many tokens`, `input is too long`), so the check is deliberately a
/// fragment match over the lowercased text rather than one exact sentence.
pub fn looks_like_context_overflow(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    const FRAGMENTS: &[&str] = &[
        "context length",
        "context_length",
        "context window",
        "context_window",
        "maximum context",
        "max context",
        "too many tokens",
        "token limit",
        "input is too long",
        "prompt is too long",
        "request too large",
        "exceeds the maximum",
        "exceeded the maximum",
    ];
    FRAGMENTS.iter().any(|fragment| lower.contains(fragment))
}

/// The completion cap for one summarizer request.
///
/// A checkpoint is extraction, not writing: capping the output keeps the
/// request's input + reserved output inside a modest model window, which is the
/// other half of a provider's context-length rejection. It is deliberately much
/// smaller than a normal turn's completion budget.
pub const COMPACTION_MAX_OUTPUT_TOKENS: u32 = 4_096;

/// The marker a bounded digest puts where it omitted the span's middle.
pub const COMPACTION_OMISSION: &str = "[... the middle of this span was omitted so the compaction request fits the summarizer budget ...]";

/// Render the shadowed span as the plain text a summarizer reads.
///
/// A span that fits `budget` estimated tokens is rendered in full, message by
/// message, exactly as before. A larger span is reduced to its OLDEST
/// `budget / 2` tokens plus its NEWEST `budget - budget / 2` tokens with the
/// omission marker between them: the head carries the original intent and the
/// tail carries the work in progress, which is what a checkpoint needs. A
/// zero budget means "unbounded" and keeps the old whole-span behaviour for
/// callers that do not configure one.
pub fn render_compaction_digest(span: &[Message], budget: usize) -> String {
    let rendered: Vec<String> = span.iter().map(render_for_summary).collect();
    let whole = rendered.join("\n");
    if budget == 0 || estimate_tokens(&whole) <= budget {
        return whole;
    }
    let marker_tokens = estimate_tokens(COMPACTION_OMISSION) + 2;
    let content_budget = budget.saturating_sub(marker_tokens);
    if content_budget == 0 {
        // The budget cannot even pay for the marker. Reporting the omission is
        // still bounded and truthful; returning the whole span would not be.
        return COMPACTION_OMISSION.to_string();
    }
    let head_budget = content_budget / 2;
    let tail_budget = content_budget - head_budget;
    let head_end = token_prefix_end(&whole, head_budget);
    let tail_start = token_suffix_start(&whole, tail_budget);
    if tail_start <= head_end || tail_start >= whole.len() {
        // The two slices would overlap or the tail could not be paid for at
        // all: keep the oldest part alone rather than duplicating or spilling
        // the whole span.
        return format!("{}\n{COMPACTION_OMISSION}", &whole[..head_end]);
    }
    format!(
        "{}\n{COMPACTION_OMISSION}\n{}",
        &whole[..head_end],
        &whole[tail_start..]
    )
}

/// The byte end of the longest prefix priced at or below `max_tokens`.
fn token_prefix_end(text: &str, max_tokens: usize) -> usize {
    let mut ascii = 0usize;
    let mut other = 0usize;
    let mut end = 0usize;
    for (index, ch) in text.char_indices() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
        if ascii.div_ceil(4) + other > max_tokens {
            break;
        }
        end = index + ch.len_utf8();
    }
    end
}

/// The byte start of the longest suffix priced at or below `max_tokens`.
fn token_suffix_start(text: &str, max_tokens: usize) -> usize {
    let mut ascii = 0usize;
    let mut other = 0usize;
    let mut start = text.len();
    for (index, ch) in text.char_indices().rev() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
        if ascii.div_ceil(4) + other > max_tokens {
            break;
        }
        start = index;
    }
    start
}

/// Estimated tokens for one message, using the same heuristic as
/// [`ContextBudget`].
pub fn estimate_message_tokens(message: &Message) -> usize {
    match message {
        Message::System { content }
        | Message::Developer { content }
        | Message::Assistant { content } => estimate_tokens(content),
        Message::User { content } => estimate_tokens(&content_to_summary_string(content)),
        // Reasoning is replayed inside its turn by DeepSeek, OpenRouter,
        // Anthropic and Responses, so it spends the same context as any other
        // message that turn sends. Pricing only signed blocks undercounted a
        // DeepSeek tool loop.
        Message::AssistantReasoning {
            content,
            provider_state,
        } => {
            estimate_tokens(content)
                + provider_state
                    .as_ref()
                    .map_or(0, |state| estimate_tokens(&state.payload.to_string()))
        }
        Message::AssistantToolCall { name, args, .. } => {
            estimate_tokens(name) + estimate_tokens(&args.to_string())
        }
        Message::ToolResult { content, .. } => estimate_tokens(content),
    }
}

/// The checkpoint output of an LLM response, provider-agnostic.
pub fn response_text(response: &ReactLlmResponse) -> String {
    match response {
        ReactLlmResponse::OpenAI(rsp) => rsp
            .choices
            .first()
            .and_then(|choice| choice.message.content.clone())
            .unwrap_or_default(),
        ReactLlmResponse::Responses(rsp) => rsp.output_text(),
    }
}

/// The preamble the compaction contract puts above a checkpoint.
///
/// Mirrors the shipped backend's own copy: the reader is told this is an
/// automatically generated checkpoint, to treat it as background, and not to
/// acknowledge it.
pub const CHECKPOINT_PREAMBLE: &str = "This is an automatically generated checkpoint condensing an earlier span of the conversation to free up context. It is the authoritative record of the work already done; the live plan and goal blocks that follow carry the current state. Treat the captured context as established background and build on it without restating it. Continue the task directly from the messages that follow, without acknowledging this checkpoint. Your completed work is already recorded here; inspect the workspace only for what the next change needs.";

/// The instruction the summarizer call carries as its final user message.
///
/// The section list is fixed, so the checkpoint shape does not drift between
/// runs, and the rules pin the things a resume actually needs: exact paths,
/// commands, error strings and identifiers survive verbatim.
pub const COMPACTION_INSTRUCTION: &str = "You are now acting as a compaction engine for this AI coding assistant. Condense the conversation ABOVE into a structured checkpoint that lets another model resume the work with no loss of essential context.

Output EXACTLY the Markdown structure below: keep every section, in order. Use terse bullets, not prose paragraphs. Write \"(none)\" for an empty section \u{2014} never drop a section.

## Primary Request and Intent
- [the user's original and evolving goals; quote verbatim where the exact wording matters]

## Key Technical Concepts
- [technologies, frameworks, patterns, and conventions in play]

## Files and Code
- [exact path: why it matters, key changes or snippets]

## Errors and Fixes
- [error: how it was resolved, plus any related user feedback]

## Pending Jobs
- [explicitly requested work not yet completed]

## Current Work
- [precisely what was in progress at this checkpoint]

## Next Step
- [the single next action, directly in line with the most recent request, or \"(none)\"]

## Critical Context
- [decisions and their rationale, constraints, user preferences, open questions, data needed to continue]

Rules:
- Write concise English engineering prose. Preserve exact file paths, commands, error strings, identifiers, numeric values, function signatures, and syntax fragments.
- Capture user feedback and explicit instructions faithfully, especially corrections.
- Do NOT mention this summarization request or that the context was compacted.
- Output only the checkpoint text: do not call any tool or take any other action.
- If the conversation already contains a <compacted-summary> block, it is a PRIOR checkpoint. Do not copy it forward verbatim: preserve still-true facts, drop stale ones, and merge newer information into a single consolidated summary under the same structure.";

/// Frame one summary as the checkpoint message the model reads.
pub fn render_checkpoint(summary: &str) -> String {
    // The shipped backend frames the replacement user message as three text
    // blocks - preamble + open tag, the summary blocks, the close tag - and the
    // adapter concatenates them with no separator. Keep the tags flush against
    // the body so the bytes match what DSH persisted.
    format!("{CHECKPOINT_PREAMBLE}\n\n<compacted-summary>{summary}</compacted-summary>")
}

/// Render one message the way the summarizer reads it.
///
/// The summarizer replays the shadowed span as plain text, so a tool call and
/// its result stay legible instead of collapsing into an opaque structure.
pub fn render_for_summary(message: &Message) -> String {
    match message {
        Message::System { content } => format!("[system] {content}"),
        Message::Developer { content } => format!("[developer] {content}"),
        Message::User { content } => {
            format!("[user] {}", content_to_summary_string(content))
        }
        Message::Assistant { content } => format!("[assistant] {content}"),
        // Raw reasoning is turn-local and never replayed across turns, so it is
        // not fed to the compaction summarizer either.
        Message::AssistantReasoning { .. } => String::new(),
        Message::AssistantToolCall { name, args, .. } => {
            format!("[assistant tool call] {name}: {args}")
        }
        Message::ToolResult { content, .. } => format!("[tool result] {content}"),
    }
}

/// How much of one carried user request is kept verbatim.
///
/// A request is the one thing a compaction may never silently drop, so every
/// folded user message is carried into the checkpoint text. The cap keeps an
/// arbitrarily long paste from defeating the compaction it is part of; the
/// tail past it is replaced by an explicit marker, never by silence.
pub const CARRIED_REQUEST_CHARS: usize = 2_000;

/// The marker a carried request puts where it was clipped.
pub const CARRIED_REQUEST_CLIPPED: &str =
    " [... the rest of this request was truncated to keep the checkpoint small]";

/// Every user request in one folded span, framed as the block a checkpoint
/// carries so none of them is lost.
///
/// The model-written summary is a paraphrase: it can omit a request, and the
/// semantic gate only proves that the required sections exist. This block is
/// built from the span itself, never from the model's answer, so the request
/// that opened the work - and every steer and follow-up folded with it -
/// reaches the next request verbatim (up to CARRIED_REQUEST_CHARS each).
///
/// A replayed checkpoint is already a summary, not a new request, so its
/// framing is skipped: carrying it would duplicate history the checkpoint
/// already condenses.
pub(crate) fn render_carried_requests(span: &[Message]) -> Option<String> {
    let mut carried: Vec<String> = Vec::new();
    // A request carried by an EARLIER checkpoint is older than anything this
    // span holds, so its bullets come first. Re-emitting them verbatim is what
    // makes the guarantee hold across repeated folds: the model's newest
    // summary cannot drop a request a prior checkpoint already carried.
    for message in span {
        let text = message_text(message);
        for prior in prior_carried_requests(&text) {
            keep_carried(&mut carried, prior);
        }
    }
    for message in span {
        let Message::User { content } = message else {
            continue;
        };
        let text = content_to_summary_string(content);
        let text = text.trim();
        if text.is_empty() || is_checkpoint_text(text) {
            continue;
        }
        let mut body: String = text.chars().take(CARRIED_REQUEST_CHARS).collect();
        if text.chars().count() > CARRIED_REQUEST_CHARS {
            body.push_str(CARRIED_REQUEST_CLIPPED);
        }
        keep_carried(&mut carried, format!("- {body}"));
    }
    if carried.is_empty() {
        return None;
    }
    Some(format!(
        "<carried-requests>\nEvery user request made in the span this checkpoint replaces, kept here so none is lost:\n{}\n</carried-requests>",
        carried.join("\n")
    ))
}

/// Add one carried bullet unless an identical one is already there.
fn keep_carried(carried: &mut Vec<String>, bullet: String) {
    if !carried.contains(&bullet) {
        carried.push(bullet);
    }
}

/// The bullets one earlier carried-requests block already holds.
fn prior_carried_requests(text: &str) -> Vec<String> {
    let open = "<carried-requests>";
    let close = "</carried-requests>";
    let Some(start) = text.find(open) else {
        return Vec::new();
    };
    let rest = &text[start + open.len()..];
    let Some(end) = rest.find(close) else {
        return Vec::new();
    };
    rest[..end]
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            line.strip_prefix("- ")
                .filter(|body| !body.is_empty())
                .map(|body| format!("- {body}"))
        })
        .collect()
}

/// One message's text, whatever role carries it.
fn message_text(message: &Message) -> String {
    match message {
        Message::System { content } | Message::Developer { content } => content.clone(),
        Message::User { content } => content_to_summary_string(content),
        Message::Assistant { content } => content.clone(),
        Message::AssistantReasoning { .. } => String::new(),
        Message::AssistantToolCall { name, args, .. } => format!("{name} {args}"),
        Message::ToolResult { content, .. } => content.clone(),
    }
}

/// Whether one user row is a compaction checkpoint rather than reader input.
fn is_checkpoint_text(text: &str) -> bool {
    text.starts_with(CHECKPOINT_PREAMBLE) || text.contains("<compacted-summary>")
}

fn content_to_summary_string(content: &Content) -> String {
    match content {
        Content::Text(s) => s.clone(),
        Content::Parts(parts) => parts
            .iter()
            .filter_map(|part| {
                if let ContentPart::Text { text } = part {
                    Some(text.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// A recoverable compaction checkpoint (issue #413).
///
/// It binds the model-written summary to the exact messages it replaced, their
/// digest, the kept tail and the model identity, so the active session can be
/// inspected and rebuilt from the original span instead of trusting the
/// summary as established history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    /// The model/provider identity that wrote the summary, when known.
    pub model: Option<String>,
    /// When the checkpoint was installed (unix seconds).
    pub created_at: u64,
    /// The replaced span's start in the pre-compaction history.
    pub source_start: usize,
    /// The replaced span's end (exclusive).
    pub source_end: usize,
    /// SHA-256 over the canonical source span.
    pub source_digest: String,
    /// The messages the checkpoint replaced, preserved for rebuild.
    pub source_span: Vec<Message>,
    /// The messages kept verbatim after the checkpoint.
    pub retained_tail: Vec<Message>,
    /// The leading system instructions kept ahead of the checkpoint.
    pub head: Vec<Message>,
    /// The installed summary: the model-written text plus the span's carried
    /// user requests, which is what a later request replays.
    pub summary: String,
    /// The summary parsed into its fixed sections (issue #413), so a reader can
    /// inspect constraints, decisions, conflicts and open tasks without
    /// re-parsing prose.
    #[serde(default)]
    pub sections: std::collections::BTreeMap<String, String>,
    /// Required sections the model omitted. A non-empty list flags a lossy
    /// checkpoint instead of silently treating it as complete.
    #[serde(default)]
    pub missing_sections: Vec<String>,
    /// Whether every required section was present.
    #[serde(default)]
    pub complete: bool,
    /// Whether the source span lives in the session's deduplicated archive
    /// (issue #424) instead of being copied into this record.
    #[serde(default)]
    pub source_archived: bool,
    /// Whether the source span exceeded its byte budget and was not stored.
    /// Such a checkpoint is explicit, not silently unrecoverable.
    #[serde(default)]
    pub source_omitted: bool,
    /// Whether the original span can still be rebuilt.
    #[serde(default = "checkpoint_recoverable_default")]
    pub recoverable: bool,
    /// The archive entry id this checkpoint references (issue #428).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_id: Option<String>,
    /// The archive payload schema this checkpoint was written with.
    #[serde(default)]
    pub archive_version: u32,
    /// SHA-256 of the exact serialized archive payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_digest: Option<String>,
    /// Exact serialized byte length of the archive payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_bytes: Option<usize>,
    /// The critical facts extracted from the shadowed source (issue #429).
    #[serde(default)]
    pub facts: Vec<CriticalFact>,
    /// Facts the summary failed to cover.
    #[serde(default)]
    pub missing_facts: Vec<CriticalFact>,
    /// Facts whose semantic equivalence could not be proven.
    #[serde(default)]
    pub inconclusive_facts: Vec<CriticalFact>,
    /// Summary claims not supported by the source.
    #[serde(default)]
    pub unsupported_claims: Vec<String>,
    /// Whether all extracted facts were covered and no unsupported claim was
    /// found.
    #[serde(default)]
    pub coverage_complete: bool,
}

/// The kind of a critical fact (issue #429).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriticalFactKind {
    /// A plain asserted fact.
    Fact,
    /// The user's goal.
    Goal,
    /// An explicit or ordinary-language constraint.
    Constraint,
    /// A decision or rejected alternative.
    Decision,
    /// An assumption the work depends on.
    Assumption,
    /// Pending work or a dependency.
    OpenTask,
    /// An item that still needs confirmation.
    OpenQuestion,
    /// An unresolved conflict.
    Conflict,
    /// A tool-verified outcome.
    VerifiedResult,
}

/// The truth polarity of a critical fact (issue #429).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactPolarity {
    /// Asserted affirmatively.
    Positive,
    /// Negated or prohibited.
    Negative,
    /// The text did not make the polarity clear.
    Unknown,
}

/// One critical fact bound to the message it came from (issue #429).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriticalFact {
    /// What kind of fact this is.
    pub kind: CriticalFactKind,
    /// The normalized subject, when it can be identified.
    pub subject: String,
    /// The normalized predicate/action.
    pub predicate: String,
    /// The object/value, including normalized numbers and units.
    pub value: String,
    /// Affirmed or negated/prohibited.
    pub polarity: FactPolarity,
    /// A condition/exception such as unless, except, if or 除非.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// The canonical condition kind (only-if, unless, except, not-only...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition_kind: Option<String>,
    /// The scope the fact applies to (for/all/within/仅...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// The original source line, trimmed (traceability).
    pub text: String,
    /// The message index in the shadowed span.
    pub source_index: usize,
    /// The source class: user, assistant, tool or system.
    pub trust: String,
}

/// The semantic validation result for one summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FactCoverage {
    /// Facts extracted from the source.
    pub facts: Vec<CriticalFact>,
    /// Facts the summary does not cover.
    pub missing: Vec<CriticalFact>,
    /// Facts the summary covers with the opposite negation polarity.
    pub contradicted: Vec<CriticalFact>,
    /// Facts whose equivalence cannot be proven (conditions, numbers, scope or
    /// structure do not line up).
    pub inconclusive: Vec<CriticalFact>,
    /// Summary marker claims absent from the source.
    pub unsupported: Vec<String>,
}

impl FactCoverage {
    /// Whether the summary covers every fact and invents none.
    pub fn complete(&self) -> bool {
        self.missing.is_empty()
            && self.contradicted.is_empty()
            && self.inconclusive.is_empty()
            && self.unsupported.is_empty()
    }
}

fn checkpoint_recoverable_default() -> bool {
    true
}

/// Default total archive budget for checkpoint source spans (issue #424).
pub const DEFAULT_CHECKPOINT_ARCHIVE_BYTES: usize = 8 * 1024 * 1024;
/// Default per-checkpoint source-span budget (issue #424).
pub const DEFAULT_CHECKPOINT_SPAN_BYTES: usize = 2 * 1024 * 1024;

/// The sections the compaction contract requires, in order.
pub const CHECKPOINT_SECTIONS: [&str; 8] = [
    "Primary Request and Intent",
    "Key Technical Concepts",
    "Files and Code",
    "Errors and Fixes",
    "Pending Jobs",
    "Current Work",
    "Next Step",
    "Critical Context",
];

/// Parse the fixed checkpoint structure into named sections.
fn parse_checkpoint_sections(summary: &str) -> std::collections::BTreeMap<String, String> {
    let mut sections: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut current: Option<String> = None;
    for line in summary.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            let name = heading.trim().to_string();
            if !name.is_empty() {
                sections.entry(name.clone()).or_default();
                current = Some(name);
            }
        } else if let Some(name) = &current {
            let entry = sections.entry(name.clone()).or_default();
            if !entry.is_empty() {
                entry.push('\n');
            }
            entry.push_str(line);
        }
    }
    for value in sections.values_mut() {
        *value = value.trim().to_string();
    }
    sections
}

/// The section bodies that must be non-empty for a checkpoint to pass the
/// semantic gate (issue #420).
const REQUIRED_NON_EMPTY_SECTIONS: [&str; 3] = [
    "Primary Request and Intent",
    "Current Work",
    "Critical Context",
];

/// Validate a model-written checkpoint before it replaces history.
///
/// Rejects missing required sections, empty required bodies, and summaries that
/// drop an explicit user constraint found in the shadowed span. The caller must
/// not install a checkpoint when this returns an error.
pub fn validate_checkpoint(summary: &str, source: &[Message]) -> Result<(), String> {
    let sections = parse_checkpoint_sections(summary);
    let missing: Vec<&str> = CHECKPOINT_SECTIONS
        .iter()
        .filter(|name| !sections.contains_key(**name))
        .copied()
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "the summary is missing required section(s): {}",
            missing.join(", ")
        ));
    }
    for name in REQUIRED_NON_EMPTY_SECTIONS {
        let body = sections.get(name).map(String::as_str).unwrap_or("").trim();
        if body.is_empty() || body.eq_ignore_ascii_case("(none)") {
            return Err(format!("the required section \"{name}\" has no content"));
        }
    }
    let summary_lower = summary.to_ascii_lowercase();
    for constraint in explicit_constraints(source) {
        if !summary_lower.contains(&constraint.to_ascii_lowercase()) {
            return Err(format!(
                "the summary dropped an explicit constraint from the shadowed span: {constraint}"
            ));
        }
    }
    let coverage = fact_coverage(summary, source);
    if !coverage.missing.is_empty() {
        let names: Vec<String> = coverage
            .missing
            .iter()
            .map(|fact| format!("{:?}: {}", fact.kind, fact.text))
            .collect();
        return Err(format!(
            "the summary does not cover critical fact(s): {}",
            names.join("; ")
        ));
    }
    if !coverage.contradicted.is_empty() {
        let names: Vec<String> = coverage
            .contradicted
            .iter()
            .map(|fact| format!("{:?}: {}", fact.kind, fact.text))
            .collect();
        return Err(format!(
            "the summary contradicts critical fact(s) by negation: {}",
            names.join("; ")
        ));
    }
    if !coverage.inconclusive.is_empty() {
        let names: Vec<String> = coverage
            .inconclusive
            .iter()
            .map(|fact| format!("{:?}: {}", fact.kind, fact.text))
            .collect();
        return Err(format!(
            "cannot prove semantic equivalence (inconclusive) for critical fact(s): {}",
            names.join("; ")
        ));
    }
    if !coverage.unsupported.is_empty() {
        return Err(format!(
            "the summary contains unsupported claim(s): {}",
            coverage.unsupported.join("; ")
        ));
    }
    Ok(())
}

/// The text and trust class of one message.
fn message_text_and_trust(message: &Message) -> (String, &'static str) {
    match message {
        Message::System { content } => (content.clone(), "system"),
        Message::Developer { content } => (content.clone(), "developer"),
        Message::User { content } => {
            let text = match content {
                Content::Text(text) => text.clone(),
                Content::Parts(parts) => parts
                    .iter()
                    .filter_map(|part| match part {
                        react::llm::ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            };
            (text, "user")
        }
        Message::Assistant { content } => (content.clone(), "assistant"),
        Message::AssistantReasoning { .. } => (String::new(), "reasoning"),
        Message::ToolResult { content, .. } => (content.clone(), "tool"),
        Message::AssistantToolCall { .. } => (String::new(), "assistant"),
    }
}

/// Normalized quantities and time expressions in a fact or sentence.
fn extract_quantities(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut quantities = Vec::new();
    let chars: Vec<char> = lower.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index].is_ascii_digit() {
            let start = index;
            while index < chars.len() && (chars[index].is_ascii_digit() || chars[index] == '.') {
                index += 1;
            }
            let number: String = chars[start..index].iter().collect();
            // HH:MM time-of-day is one quantity, not two bare numbers.
            if index + 2 < chars.len()
                && chars[index] == ':'
                && chars[index + 1].is_ascii_digit()
                && chars[index + 2].is_ascii_digit()
            {
                quantities.push(format!("{number}:{}{}", chars[index + 1], chars[index + 2]));
                index += 3;
                continue;
            }
            let rest: String = chars[index..].iter().take(12).collect();
            let unit = if rest.starts_with("ms") {
                Some("ms")
            } else if rest.starts_with("seconds")
                || rest.starts_with("second")
                || rest.starts_with("sec")
                || rest.starts_with("s ")
                || rest.starts_with("s,")
                || rest.starts_with("s") && !rest.starts_with("sh")
            {
                Some("s")
            } else if rest.starts_with("minutes")
                || rest.starts_with("minute")
                || rest.starts_with("min")
                || rest.starts_with("m ")
                || rest.starts_with("m,")
            {
                Some("m")
            } else if rest.starts_with("hours")
                || rest.starts_with("hour")
                || rest.starts_with("hr")
                || rest.starts_with("h ")
                || rest.starts_with("h,")
            {
                Some("h")
            } else if rest.starts_with("days") || rest.starts_with("day") || rest.starts_with("d ")
            {
                Some("d")
            } else if rest.starts_with('%') {
                Some("%")
            } else if rest.starts_with("mb") {
                Some("mb")
            } else if rest.starts_with("gb") {
                Some("gb")
            } else if rest.starts_with("kb") {
                Some("kb")
            } else {
                None
            };
            if let Some(unit) = unit {
                quantities.push(format!("{number}{unit}"));
                index += unit.len();
            } else {
                quantities.push(number);
            }
        } else if "天日周月年小时分钟秒次元".contains(chars[index]) {
            // Chinese unit attached to the preceding number: reconstruct it.
            let start = quantities.len().saturating_sub(1);
            if let Some(last) = quantities.get_mut(start)
                && last.chars().all(|c| c.is_ascii_digit())
            {
                let unit = match chars[index] {
                    '天' | '日' => "d",
                    '周' => "w",
                    '月' => "mo",
                    '年' => "y",
                    '小' => "h",
                    '时' => "h",
                    '分' => "m",
                    '钟' => "m",
                    '秒' => "s",
                    '次' => "x",
                    '元' => "cny",
                    _ => "",
                };
                last.push_str(unit);
            }
            index += 1;
        } else {
            index += 1;
        }
    }
    const TIMES: &[&str] = &[
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
        "周一",
        "周二",
        "周三",
        "周四",
        "周五",
        "周六",
        "周日",
        "周一",
        "上午",
        "下午",
        "晚上",
        "今天",
        "明天",
        "昨天",
    ];
    for time in TIMES {
        if lower.contains(time) {
            quantities.push((*time).to_string());
        }
    }
    quantities.sort();
    quantities.dedup();
    quantities
}

fn condition_marker(lower: &str) -> Option<(&'static str, usize)> {
    const MARKERS: &[&str] = &[
        "not only", "only if", "unless", "except", "within", "before", "after", "until", "如果",
        "除非", "除了", "只有", "不仅", "之前", "之后", "以内",
    ];
    MARKERS
        .iter()
        .filter_map(|marker| lower.find(marker).map(|index| (*marker, index)))
        .min_by_key(|(_, index)| *index)
}

fn scope_marker(lower: &str) -> Option<(&'static str, usize)> {
    const MARKERS: &[&str] = &["for all", "across", "for ", "all ", "仅", "所有", "对于"];
    MARKERS
        .iter()
        .filter_map(|marker| lower.find(marker).map(|index| (*marker, index)))
        .min_by_key(|(_, index)| *index)
}

/// Parse the structured semantics of one fact-like line.
struct FactSemantics {
    subject: String,
    predicate: String,
    value: String,
    polarity: FactPolarity,
    condition: Option<String>,
    condition_kind: Option<String>,
    scope: Option<String>,
}

fn canonical_condition(marker: &str) -> &'static str {
    match marker {
        "only if" => "only-if",
        "not only" => "not-only",
        "if " => "if",
        "when " => "when",
        "unless" => "unless",
        "except" => "except",
        "within" => "within",
        "before" => "before",
        "after" => "after",
        "until" => "until",
        "如果" => "如果",
        "除非" => "除非",
        "除了" => "除了",
        "只有" => "only-if",
        "不仅" => "not-only",
        "之前" => "before",
        "之后" => "after",
        "以内" => "within",
        _ => "condition",
    }
}

fn parse_fact_semantics(text: &str) -> FactSemantics {
    let lower = text.trim().to_ascii_lowercase();
    let mut core = lower.clone();
    for marker in [
        "constraint:",
        "decision:",
        "todo:",
        "conflict:",
        "goal:",
        "objective:",
        "pending:",
        "next step:",
        "assumption:",
        "question:",
    ] {
        if let Some(rest) = core.strip_prefix(marker) {
            core = rest.trim().to_string();
        }
    }
    let condition_kind =
        condition_marker(&lower).map(|(marker, _)| canonical_condition(marker).to_string());
    let condition = condition_marker(&lower)
        .map(|(marker, index)| lower[index + marker.len()..].trim().to_string())
        .filter(|value| !value.is_empty());
    let scope = scope_marker(&lower)
        .map(|(marker, index)| lower[index + marker.len()..].trim().to_string())
        .filter(|value| !value.is_empty());
    let not_only = lower.contains("not only");
    let negative = !not_only && negative_polarity(&lower);
    let polarity = if negative {
        FactPolarity::Negative
    } else if not_only || !core.is_empty() {
        FactPolarity::Positive
    } else {
        FactPolarity::Unknown
    };
    for marker in [
        "must not", "do not", "don't", "never", "must", "should", "please", "不要", "禁止", "不得",
        "不能", "不可", "必须", "请",
    ] {
        core = core.replace(marker, " ");
    }
    // Isolate the conditioned/main clause before parsing subject/object.
    if let Some((_, index)) = condition_marker(&core) {
        core = core[..index].to_string();
    }
    let quantities = extract_quantities(&lower).join(" ");
    if !lower.is_ascii() {
        // Chinese has no whitespace-delimited subject/predicate; keep the
        // normalized clause as the predicate and quantities as the value.
        let predicate = core.split_whitespace().collect::<Vec<_>>().join(" ");
        return FactSemantics {
            subject: String::new(),
            predicate: if predicate.is_empty() {
                lower.clone()
            } else {
                predicate
            },
            value: quantities,
            polarity,
            condition,
            condition_kind,
            scope,
        };
    }
    let mut subject = String::new();
    let mut predicate = String::new();
    let mut value = String::new();
    let mut left = core.trim().to_string();
    for separator in [
        " is ", " are ", " on ", " to ", " in ", " at ", " as ", " from ", " into ", " with ",
        " by ",
    ] {
        if let Some(index) = left.find(separator) {
            value = left[index + separator.len()..].trim().to_string();
            left = left[..index].trim().to_string();
            break;
        }
    }
    let words: Vec<&str> = left.split_whitespace().collect();
    if let Some((last, rest)) = words.split_last() {
        predicate = (*last).to_string();
        subject = rest.join(" ");
    }
    if predicate.is_empty() {
        predicate = lower.clone();
    }
    if !quantities.is_empty() {
        if value.is_empty() {
            value = quantities;
        } else {
            value = format!("{value} {quantities}");
        }
    }
    FactSemantics {
        subject,
        predicate,
        value,
        polarity,
        condition,
        condition_kind,
        scope,
    }
}

/// Extract the critical facts a summary must preserve (issue #429).
///
/// This is intentionally deterministic and conservative: explicit markers,
/// ordinary-language constraint verbs in USER turns, the first user goal, and
/// tool results. Paraphrases are matched by keyword coverage, not exact text.
pub fn extract_critical_facts(source: &[Message]) -> Vec<CriticalFact> {
    let mut facts: Vec<CriticalFact> = Vec::new();
    for (index, message) in source.iter().enumerate() {
        let (mut text, trust) = message_text_and_trust(message);
        text = text.replace("</compacted-summary>", "");
        if trust == "tool" {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let semantics = parse_fact_semantics(trimmed);
                facts.push(CriticalFact {
                    kind: CriticalFactKind::VerifiedResult,
                    subject: semantics.subject,
                    predicate: semantics.predicate,
                    value: semantics.value,
                    polarity: semantics.polarity,
                    condition: semantics.condition,
                    condition_kind: semantics.condition_kind,
                    scope: semantics.scope,
                    text: trimmed.chars().take(200).collect(),
                    source_index: index,
                    trust: trust.to_string(),
                });
            }
        }
        // Goals, constraints, decisions, open tasks and conflicts are the
        // reader's facts; assistant acknowledgements such as "Decided." are
        // not independent critical facts. Tool outcomes are handled above.
        if trust != "user" {
            continue;
        }
        for line in text.lines() {
            let line = line.trim().trim_start_matches(&['-', '*', ' '][..]).trim();
            if line.is_empty() {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            let kind = if lower.contains("constraint:")
                || (trust == "user" && ordinary_constraint(&lower))
            {
                CriticalFactKind::Constraint
            } else if lower.starts_with("goal:")
                || lower.contains("goal:")
                || lower.starts_with("objective:")
            {
                CriticalFactKind::Goal
            } else if lower.starts_with("decision")
                || lower.contains("decision:")
                || lower.contains("decided")
                || lower.contains("we chose")
                || lower.contains("rejected alternative")
            {
                CriticalFactKind::Decision
            } else if lower.contains("todo:")
                || lower.contains("pending:")
                || lower.contains("next step:")
                || lower.contains("still need")
            {
                CriticalFactKind::OpenTask
            } else if lower.contains("conflict:") || lower.contains("contradict") {
                CriticalFactKind::Conflict
            } else if lower.contains("assumption:")
                || lower.contains("assume ")
                || lower.contains("假设")
            {
                CriticalFactKind::Assumption
            } else if lower.contains("question:")
                || lower.contains("open question")
                || lower.contains("needs confirmation")
                || lower.contains("待确认")
            {
                CriticalFactKind::OpenQuestion
            } else {
                continue;
            };
            let semantics = parse_fact_semantics(line);
            facts.push(CriticalFact {
                kind,
                subject: semantics.subject,
                predicate: semantics.predicate,
                value: semantics.value,
                polarity: semantics.polarity,
                condition: semantics.condition,
                condition_kind: semantics.condition_kind,
                scope: semantics.scope,
                text: line.chars().take(200).collect(),
                source_index: index,
                trust: trust.to_string(),
            });
        }
    }
    facts.sort_by(|a, b| (a.source_index, &a.text).cmp(&(b.source_index, &b.text)));
    facts.dedup_by(|a, b| a.kind == b.kind && a.text == b.text);
    facts
}

fn ordinary_constraint(lower: &str) -> bool {
    lower.starts_with("never ")
        || lower.contains(" must ")
        || lower.contains("must not")
        || lower.contains("do not ")
        || lower.contains("don't ")
        || lower.contains("required to ")
        || lower.contains(" unless ")
        || lower.contains(" except ")
        || lower.contains(" only if ")
        || lower.contains("not only ")
        || lower.contains("不要")
        || lower.contains("禁止")
        || lower.contains("不得")
        || lower.contains("不能")
        || lower.contains("不可")
        || lower.contains("除非")
        || lower.contains("除了")
        || lower.contains("只有")
        || lower.contains("不仅")
}

fn fact_keywords(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "must", "not", "never",
        "should", "would", "could", "use", "using", "was", "were", "are", "have", "has", "but",
    ];
    let mut out = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        let word = word.to_ascii_lowercase();
        if word.is_empty() {
            continue;
        }
        if word.is_ascii() {
            if word.chars().count() >= 3 && !STOP.contains(&word.as_str()) {
                out.push(word);
            }
        } else {
            // Chinese has no word delimiters here: 2-character n-grams make
            // paraphrase matching meaningful without a full segmenter.
            let chars: Vec<char> = word.chars().collect();
            if chars.len() <= 2 {
                out.push(word);
            } else {
                for pair in chars.windows(2) {
                    out.push(pair.iter().collect());
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn negative_polarity(text: &str) -> bool {
    let lower = text
        .to_ascii_lowercase()
        .replace("not only", " ")
        .replace("不仅", " ");
    [
        " not ", "not ", "never", "no ", "don't", "do not", "without", "avoid", "must not", "不要",
        "禁止", "不得", "不能", "不可", "勿", "别",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StructuredMatch {
    Covered,
    Opposite,
    Inconclusive,
    NoCandidate,
}

fn keywords_cover(required: &[String], haystack: &str) -> bool {
    if required.is_empty() {
        return true;
    }
    let hits = required
        .iter()
        .filter(|keyword| haystack.contains(keyword.as_str()))
        .count();
    hits * 2 >= required.len()
        || required
            .iter()
            .any(|keyword| keyword.chars().count() >= 6 && haystack.contains(keyword.as_str()))
}

fn structured_fact_match(fact: &CriticalFact, sentence: &str) -> StructuredMatch {
    let sentence_lower = sentence.to_ascii_lowercase();
    let keywords = fact_keywords(&fact.text);
    if keywords.is_empty() {
        return StructuredMatch::Covered;
    }
    if !keywords_cover(&keywords, &sentence_lower) {
        return StructuredMatch::NoCandidate;
    }
    // Numbers, units and time expressions must survive exactly.
    for quantity in extract_quantities(&fact.text) {
        if !sentence_lower.contains(&quantity) {
            return StructuredMatch::Inconclusive;
        }
    }
    // The condition KIND is semantic: only-if must not become after.
    if let Some(kind) = &fact.condition_kind {
        let sentence_kind =
            condition_marker(&sentence_lower).map(|(marker, _)| canonical_condition(marker));
        if sentence_kind != Some(kind.as_str()) {
            return StructuredMatch::Inconclusive;
        }
    }
    // Conditions/exceptions must survive, with their own terms.
    if let Some(condition) = &fact.condition {
        let condition_keywords = fact_keywords(condition);
        let has_marker = condition_marker(&sentence_lower).is_some();
        if !has_marker && !keywords_cover(&condition_keywords, &sentence_lower) {
            return StructuredMatch::Inconclusive;
        }
    }
    if let Some(scope) = &fact.scope {
        let scope_keywords = fact_keywords(scope);
        if !keywords_cover(&scope_keywords, &sentence_lower) {
            return StructuredMatch::Inconclusive;
        }
    }
    let sentence_negative = negative_polarity(&sentence_lower);
    let fact_negative = fact.polarity == FactPolarity::Negative;
    if fact.polarity != FactPolarity::Unknown && sentence_negative != fact_negative {
        return StructuredMatch::Opposite;
    }
    // The predicate must be present too; keyword overlap alone is not enough.
    let predicate = fact_keywords(&fact.predicate);
    if !keywords_cover(&predicate, &sentence_lower) {
        return StructuredMatch::Inconclusive;
    }
    StructuredMatch::Covered
}

/// Validate summary coverage of critical facts and reject invented marker
/// claims (issue #429).
pub fn fact_coverage(summary: &str, source: &[Message]) -> FactCoverage {
    let facts = extract_critical_facts(source);
    let sentences: Vec<String> = summary
        .split(['\n', '.', ';'])
        .map(str::trim)
        .filter(|sentence| !sentence.is_empty())
        .map(str::to_string)
        .collect();
    let mut missing = Vec::new();
    let mut contradicted = Vec::new();
    let mut inconclusive = Vec::new();
    for fact in &facts {
        let mut covered = false;
        let mut opposite = false;
        let mut ambiguous = false;
        for sentence in &sentences {
            match structured_fact_match(fact, sentence) {
                StructuredMatch::Covered => {
                    covered = true;
                    break;
                }
                StructuredMatch::Opposite => opposite = true,
                StructuredMatch::Inconclusive => ambiguous = true,
                StructuredMatch::NoCandidate => {}
            }
        }
        if covered {
            continue;
        }
        if opposite {
            contradicted.push(fact.clone());
        } else if ambiguous {
            inconclusive.push(fact.clone());
        } else {
            missing.push(fact.clone());
        }
    }
    let source_lower = source
        .iter()
        .map(|message| message_text_and_trust(message).0.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    let mut unsupported = Vec::new();
    for line in summary.lines() {
        let lower = line.trim().to_ascii_lowercase();
        let claimed = lower.contains("decision:")
            || lower.contains("constraint:")
            || lower.contains("conflict:")
            || lower.contains("todo:");
        if !claimed {
            continue;
        }
        // The marker word itself is not evidence; a claim needs at least one
        // distinctive token that the source actually contains.
        let markers = [
            "decision",
            "constraint",
            "conflict",
            "todo",
            "pending",
            "goal",
        ];
        let keywords: Vec<String> = fact_keywords(line)
            .into_iter()
            .filter(|keyword| !markers.contains(&keyword.as_str()))
            .collect();
        if keywords.is_empty() {
            continue;
        }
        let supported = keywords
            .iter()
            .any(|keyword| source_lower.contains(keyword.as_str()));
        if !supported {
            unsupported.push(line.trim().to_string());
        }
    }
    FactCoverage {
        facts,
        missing,
        contradicted,
        inconclusive,
        unsupported,
    }
}

/// Explicit constraints in a span, for the semantic gate.
///
/// Only the documented marker is treated as authoritative; broader prose
/// heuristics would reject high-quality summaries for wording differences.
fn explicit_constraints(source: &[Message]) -> Vec<String> {
    let mut constraints = Vec::new();
    for message in source {
        let text = match message {
            Message::System { content } | Message::Developer { content } => content.as_str(),
            Message::User { content } => match content {
                Content::Text(text) => text.as_str(),
                Content::Parts(_) => "",
            },
            Message::Assistant { content } => content.as_str(),
            Message::AssistantReasoning { .. }
            | Message::AssistantToolCall { .. }
            | Message::ToolResult { .. } => "",
        };
        let text = text.replace("</compacted-summary>", "");
        for line in text.lines() {
            let trimmed = line.trim().trim_start_matches(&['-', '*', ' '][..]).trim();
            if trimmed.to_ascii_lowercase().starts_with("constraint:") {
                constraints.push(trimmed.to_string());
            }
        }
    }
    constraints
}

/// The recoverability of one checkpoint's source (issue #428).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointSourceStatus {
    /// The source resolves and its digest matches.
    Valid,
    /// No source is retained (omitted or a missing archive entry).
    Unavailable,
    /// A source exists but failed a digest, length or identity check.
    Corrupted(String),
    /// The archive/checkpoint schema is not supported by this build.
    Incompatible(String),
}

impl std::fmt::Display for CheckpointSourceStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CheckpointSourceStatus::Valid => write!(f, "valid"),
            CheckpointSourceStatus::Unavailable => write!(f, "unavailable"),
            CheckpointSourceStatus::Corrupted(reason) => write!(f, "corrupted: {reason}"),
            CheckpointSourceStatus::Incompatible(reason) => write!(f, "incompatible: {reason}"),
        }
    }
}

impl Checkpoint {
    /// Whether an INLINE preserved source matches its digest.
    ///
    /// Archived spans require the session archive to recompute the digest; use
    /// [`AgentSession::checkpoint_source_status`] for those (issue #428).
    pub fn source_is_intact(&self) -> bool {
        if self.source_omitted || self.source_archived {
            return false;
        }
        digest_messages(&self.source_span) == self.source_digest
    }

    /// One named section of the summary, when the model wrote it.
    pub fn section(&self, name: &str) -> Option<&str> {
        self.sections.get(name).map(String::as_str)
    }
}

/// SHA-256 over arbitrary bytes (archive payload identity).
fn digest_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// SHA-256 over the canonical JSON of a message span.
fn digest_messages(messages: &[Message]) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(messages).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// AgentSession stores conversation history and session state for the ReAct engine.
/// Implements ReactSession trait for integration with the react crate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSession {
    messages: Vec<Message>,
    context: JsonValue,
    metadata: SessionMetadata,
    /// Schema generation of this serialized session (issue #419). Files from
    /// before the field load as 0 and are treated as generation 1.
    #[serde(default)]
    schema_version: u32,
    /// Compaction checkpoints, oldest first (issue #413). Older session files
    /// have no field and load with none.
    #[serde(default)]
    checkpoints: Vec<Checkpoint>,
    /// Deduplicated checkpoint source spans, keyed by their digest
    /// (issue #424): repeated or identical spans are stored once.
    #[serde(default)]
    archive: std::collections::BTreeMap<String, Vec<Message>>,
    /// The archive payload schema (issue #428).
    #[serde(default = "archive_schema_default")]
    archive_schema: u32,
    /// Recorded serialized byte size per archive entry, for integrity checks.
    #[serde(default)]
    archive_entry_bytes: std::collections::BTreeMap<String, usize>,
    /// Full metadata for archived payloads (issue #428).
    #[serde(default)]
    archive_entries: std::collections::BTreeMap<String, ArchiveEntryMeta>,
    /// The total archive byte budget.
    #[serde(default = "checkpoint_archive_budget_default")]
    checkpoint_archive_budget: usize,
    /// The per-checkpoint source-span byte budget.
    #[serde(default = "checkpoint_span_budget_default")]
    checkpoint_span_budget: usize,
}

/// The current archive payload schema.
pub const ARCHIVE_SCHEMA_VERSION: u32 = 1;

/// Integrity metadata stored beside one archived payload (issue #428).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveEntryMeta {
    /// The archive payload schema used when the entry was written.
    pub schema: u32,
    /// The canonical source-span digest.
    pub source_digest: String,
    /// SHA-256 of the serialized payload bytes.
    pub payload_digest: String,
    /// Exact serialized byte length.
    pub bytes: usize,
}

fn archive_schema_default() -> u32 {
    ARCHIVE_SCHEMA_VERSION
}

fn checkpoint_archive_budget_default() -> usize {
    DEFAULT_CHECKPOINT_ARCHIVE_BYTES
}

fn checkpoint_span_budget_default() -> usize {
    DEFAULT_CHECKPOINT_SPAN_BYTES
}

/// The current serialized session schema (issue #419).
///
/// Generation 7 removed the persisted thinking summary: reasoning is
/// turn-local, so the session no longer stores a summary beside the messages.
/// Older files that still carry a `thinking` field load because unknown
/// fields are ignored.
pub const SESSION_SCHEMA_VERSION: u32 = 7;

/// Timestamps and counters stored with an [`AgentSession`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetadata {
    /// Unix timestamp when the session was created.
    pub created_at: u64,
    /// Unix timestamp of the last update.
    pub updated_at: u64,
    /// Number of messages recorded so far.
    pub message_count: usize,
}

impl AgentSession {
    /// Create an empty session.
    pub fn new() -> Self {
        Self {
            messages: Vec::new(),
            context: JsonValue::Null,
            metadata: SessionMetadata {
                created_at: current_timestamp(),
                updated_at: current_timestamp(),
                message_count: 0,
            },
            schema_version: SESSION_SCHEMA_VERSION,
            checkpoints: Vec::new(),
            archive: std::collections::BTreeMap::new(),
            archive_schema: ARCHIVE_SCHEMA_VERSION,
            archive_entry_bytes: std::collections::BTreeMap::new(),
            archive_entries: std::collections::BTreeMap::new(),
            checkpoint_archive_budget: DEFAULT_CHECKPOINT_ARCHIVE_BYTES,
            checkpoint_span_budget: DEFAULT_CHECKPOINT_SPAN_BYTES,
        }
    }

    /// Append a user message.
    pub fn add_user(&mut self, content: String) {
        self.messages.push(Message::User {
            content: Content::Text(content),
        });
        self.update_metadata();
    }

    /// Append a user message holding arbitrary [`Content`].
    ///
    /// Multimodal turns (text plus images) arrive as
    /// [`Content::Parts`]; vendors render each part the way their
    /// API expects, and [`ContextBudget::estimate_session`] keeps
    /// counting only the text, so a pasted screenshot does not
    /// masquerade as a prompt of base64.
    pub fn add_user_content(&mut self, content: Content) {
        self.messages.push(Message::User { content });
        self.update_metadata();
    }

    /// Append an assistant message.
    pub fn add_assistant(&mut self, content: String) {
        self.messages.push(Message::Assistant { content });
        self.update_metadata();
    }

    /// Append a tool result to the history (issue #429 harnesses).
    pub fn add_tool_result(&mut self, tool_call_id: String, content: String) {
        self.messages.push(Message::ToolResult {
            tool_call_id,
            content,
        });
        self.update_metadata();
    }

    fn update_metadata(&mut self) {
        self.metadata.updated_at = current_timestamp();
        self.metadata.message_count = self.messages.len();
    }

    /// Take the history, leaving the session empty.
    pub fn take_messages(&mut self) -> Vec<Message> {
        let msgs = std::mem::take(&mut self.messages);
        self.update_metadata();
        msgs
    }

    /// Replace the conversation history.
    pub fn restore_messages(&mut self, messages: Vec<Message>) {
        self.messages = messages;
        self.update_metadata();
    }

    /// Number of messages.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Whether there are no messages.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Borrow the conversation history.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Append a message of any kind.
    pub fn push(&mut self, msg: Message) {
        self.messages.push(msg);
        self.update_metadata();
    }

    /// The opaque session context value.
    pub fn session_context(&self) -> JsonValue {
        self.context.clone()
    }

    /// Replace the session context value.
    pub fn set_session_context(&mut self, context: JsonValue) {
        self.context = context;
    }

    /// Reset the session context to null.
    pub fn clear_session_context(&mut self) {
        self.context = JsonValue::Null;
    }

    /// Write the session to `path` as pretty JSON.
    pub fn save(&self, path: &str) -> Result<(), std::io::Error> {
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(path, json)
    }

    /// Load the session from a JSON file at `path`.
    pub fn restore(&mut self, path: &str) -> Result<(), std::io::Error> {
        let json = std::fs::read_to_string(path)?;
        self.restore_from_json(&json)
    }

    /// Load the session from a JSON string.
    pub fn restore_from_json(&mut self, json: &str) -> Result<(), std::io::Error> {
        let restored: AgentSession = serde_json::from_str(json).map_err(std::io::Error::other)?;
        // Validate before mutating: a rejected file must leave the caller's
        // session exactly as it was.
        if restored.archive_schema > ARCHIVE_SCHEMA_VERSION {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "archive schema {} is newer than this build supports ({ARCHIVE_SCHEMA_VERSION})",
                    restored.archive_schema
                ),
            ));
        }
        if restored.schema_version > SESSION_SCHEMA_VERSION {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "session schema {} is newer than this build supports ({SESSION_SCHEMA_VERSION})",
                    restored.schema_version
                ),
            ));
        }
        for index in 0..restored.checkpoints.len() {
            match restored.checkpoint_source_status(index) {
                CheckpointSourceStatus::Valid => {}
                CheckpointSourceStatus::Unavailable => {
                    // An explicitly omitted span is allowed to restore as
                    // unrecoverable; a missing archive entry is not.
                    if !restored.checkpoints[index].source_omitted {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("checkpoint {index} source is unavailable"),
                        ));
                    }
                }
                CheckpointSourceStatus::Corrupted(reason) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("checkpoint {index} source is corrupted: {reason}"),
                    ));
                }
                CheckpointSourceStatus::Incompatible(reason) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("checkpoint {index} archive is incompatible: {reason}"),
                    ));
                }
            }
        }
        self.messages = restored.messages;
        self.context = restored.context;
        self.metadata = restored.metadata;
        self.schema_version = if restored.schema_version == 0 {
            // Generation 1 files predate the field; adopt the current schema.
            SESSION_SCHEMA_VERSION
        } else {
            restored.schema_version
        };
        self.checkpoints = restored.checkpoints;
        self.archive = restored.archive;
        self.archive_schema = restored.archive_schema;
        self.archive_entry_bytes = restored.archive_entry_bytes;
        self.archive_entries = restored.archive_entries;
        self.checkpoint_archive_budget = restored.checkpoint_archive_budget;
        self.checkpoint_span_budget = restored.checkpoint_span_budget;
        Ok(())
    }

    /// Serialize the session to pretty JSON.
    pub fn to_json_string(&self) -> Result<String, std::io::Error> {
        serde_json::to_string_pretty(self).map_err(std::io::Error::other)
    }

    /// Drop all messages except system messages and reset the context.
    pub fn clear(&mut self) {
        self.messages
            .retain(|msg| matches!(msg, Message::System { .. }));
        self.context = JsonValue::Null;
        self.metadata.updated_at = current_timestamp();
    }

    /// Split the history for a compaction that retains a priced recent tail.
    ///
    /// This is the contract scheme: walk back from the newest message
    /// accumulating prices until `retain_tokens` is reached, then walk that
    /// boundary FORWARD until it sits on a tool-pairing balanced cut, so a cut
    /// never lands between a call and its result. A system prompt at the head is
    /// never folded, because the instructions the session runs under are not
    /// history.
    ///
    /// `retain_tokens` of zero means "condense everything safe", which is what
    /// the manual command asks for: it prices the tail anyway and then keeps
    /// walking the boundary back to the head.
    ///
    /// Returns the older span and the tail, or `None` when nothing can be
    /// folded: an empty history, everything already needed, or a boundary that
    /// would reach the head.
    pub fn split_for_compaction_at(
        &self,
        retain_tokens: usize,
    ) -> Option<(Vec<Message>, Vec<Message>)> {
        let len = self.messages.len();
        if len == 0 {
            return None;
        }
        let first = system_head_len(&self.messages);
        // Walk back from the newest end, pricing as we go, until the tail is
        // worth `retain_tokens`. At zero this settles on the last message, so
        // the boundary then walks forward from there under the pairing rule.
        let mut accumulated = 0usize;
        let mut keep_from = len;
        for index in (0..len).rev() {
            accumulated += estimate_message_tokens(&self.messages[index]);
            keep_from = index;
            if accumulated >= retain_tokens {
                break;
            }
        }
        if keep_from <= first {
            return None;
        }
        // Never split a call from its result: move the boundary forward (toward
        // the newest end) until the cut is balanced.
        while keep_from > first && !cut_is_balanced(&self.messages, keep_from) {
            keep_from -= 1;
        }
        if keep_from <= first {
            return None;
        }
        Some((
            self.messages[first..keep_from].to_vec(),
            self.messages[keep_from..].to_vec(),
        ))
    }

    /// Split the history keeping the newest `keep_recent` messages verbatim.
    ///
    /// The message-count form of [`Self::split_for_compaction_at`], for callers
    /// with no price for the tail. The same head protection and pairing rule
    /// apply, so a boundary chosen this way is as safe as a priced one.
    pub fn split_for_compaction(&self, keep_recent: usize) -> Option<(Vec<Message>, Vec<Message>)> {
        let len = self.messages.len();
        if len <= keep_recent {
            return None;
        }
        let first = system_head_len(&self.messages);
        let mut keep_from = len.saturating_sub(keep_recent);
        if keep_from <= first {
            return None;
        }
        while keep_from > first && !cut_is_balanced(&self.messages, keep_from) {
            keep_from -= 1;
        }
        if keep_from <= first {
            return None;
        }
        Some((
            self.messages[first..keep_from].to_vec(),
            self.messages[keep_from..].to_vec(),
        ))
    }

    /// Install a model-written checkpoint over the older span, keeping the
    /// recent tail verbatim.
    ///
    /// This is the real condensation the `/compact` command performs: the
    /// caller serializes the returned older span, asks the model for a
    /// structured summary, and hands the text back here. The checkpoint
    /// replaces that span as one user-role message framed in
    /// `<compacted-summary>` tags, which is the shape the compaction contract
    /// specifies, and the recent tail follows it untouched.
    ///
    /// Returns the number of messages the checkpoint replaced. Zero means the
    /// history was not compactable and nothing was written.
    ///
    /// The system prompt at the head, when there is one, stays ahead of the
    /// checkpoint: it is the session instructions, not history, and folding it
    /// away would drop the rules the conversation runs under.
    pub fn install_checkpoint(&mut self, keep_recent: usize, summary: &str) -> usize {
        self.install_checkpoint_at(keep_recent, summary)
    }

    /// Install a checkpoint selected by message count, keeping `keep_recent`.
    ///
    /// The priced form is [`Self::install_priced_checkpoint`], for callers that
    /// measure the tail in tokens rather than messages.
    pub fn install_checkpoint_at(&mut self, keep_recent: usize, summary: &str) -> usize {
        let Some((removed, recent)) = self.split_for_compaction(keep_recent) else {
            return 0;
        };
        self.replace_span_with_checkpoint(removed, recent, summary, None)
    }

    /// Install a checkpoint over a token-priced span.
    ///
    /// Prefer this when the caller prices the tail: `retain_tokens` is the same
    /// budget [`Self::split_for_compaction_at`] selected with, so the span the
    /// model was asked about is exactly the span this replaces.
    pub fn install_priced_checkpoint(&mut self, retain_tokens: usize, summary: &str) -> usize {
        self.install_priced_checkpoint_with(retain_tokens, summary, None)
    }

    /// The priced form with the model identity recorded on the checkpoint
    /// (issue #413).
    pub fn install_priced_checkpoint_with(
        &mut self,
        retain_tokens: usize,
        summary: &str,
        model: Option<String>,
    ) -> usize {
        let Some((removed, recent)) = self.split_for_compaction_at(retain_tokens) else {
            return 0;
        };
        self.replace_span_with_checkpoint(removed, recent, summary, model)
    }

    /// The checkpoints installed on this session, oldest first.
    pub fn checkpoints(&self) -> &[Checkpoint] {
        &self.checkpoints
    }

    /// Rebuild the active history from a checkpoint's preserved source span
    /// (issue #413). Returns false for an unknown index.
    ///
    /// The head, the original span and the retained tail are restored exactly;
    /// messages added after the checkpoint are not silently mixed in.
    pub fn restore_checkpoint(&mut self, index: usize) -> bool {
        let Some(checkpoint) = self.checkpoints.get(index).cloned() else {
            return false;
        };
        if self.checkpoint_source_status(index) != CheckpointSourceStatus::Valid {
            return false;
        }
        let Some(source) = self.checkpoint_source(index).map(<[Message]>::to_vec) else {
            return false;
        };
        let mut restored = checkpoint.head.clone();
        restored.extend(source);
        restored.extend(checkpoint.retained_tail.clone());
        self.restore_messages(restored);
        true
    }

    /// Resolve and verify one checkpoint's source against its recorded digest
    /// (issue #428). Presence of an archive key is not enough: the payload,
    /// length and digest must all agree.
    pub fn checkpoint_source_status(&self, index: usize) -> CheckpointSourceStatus {
        let Some(checkpoint) = self.checkpoints.get(index) else {
            return CheckpointSourceStatus::Unavailable;
        };
        if checkpoint.source_omitted {
            return CheckpointSourceStatus::Unavailable;
        }
        if checkpoint.source_start > checkpoint.source_end {
            return CheckpointSourceStatus::Corrupted(format!(
                "invalid source range {}..{} (start > end)",
                checkpoint.source_start, checkpoint.source_end
            ));
        }
        let expected_len = checkpoint.source_end - checkpoint.source_start;
        if !checkpoint.source_archived {
            let source = checkpoint.source_span.as_slice();
            if source.len() != expected_len {
                return CheckpointSourceStatus::Corrupted(format!(
                    "span length {} does not match recorded range {}..{}",
                    source.len(),
                    checkpoint.source_start,
                    checkpoint.source_end
                ));
            }
            let digest = digest_messages(source);
            if digest != checkpoint.source_digest {
                return CheckpointSourceStatus::Corrupted(format!(
                    "inline digest {digest} does not match recorded {}",
                    checkpoint.source_digest
                ));
            }
            return CheckpointSourceStatus::Valid;
        }

        let Some(payload) = self.archive.get(&checkpoint.source_digest) else {
            return CheckpointSourceStatus::Unavailable;
        };
        let payload_bytes = serde_json::to_vec(payload).unwrap_or_default();
        let payload_digest = digest_bytes(&payload_bytes);
        let source_digest = digest_messages(payload);
        if payload.len() != expected_len {
            return CheckpointSourceStatus::Corrupted(format!(
                "archived span length {} does not match recorded range {}..{}",
                payload.len(),
                checkpoint.source_start,
                checkpoint.source_end
            ));
        }
        if source_digest != checkpoint.source_digest {
            return CheckpointSourceStatus::Corrupted(format!(
                "archived source digest {source_digest} does not match recorded {}",
                checkpoint.source_digest
            ));
        }
        if checkpoint.archive_version > ARCHIVE_SCHEMA_VERSION {
            return CheckpointSourceStatus::Incompatible(format!(
                "checkpoint archive schema {} is newer than {ARCHIVE_SCHEMA_VERSION}",
                checkpoint.archive_version
            ));
        }
        match self.archive_entries.get(&checkpoint.source_digest) {
            Some(meta) => {
                if meta.schema > ARCHIVE_SCHEMA_VERSION {
                    return CheckpointSourceStatus::Incompatible(format!(
                        "archive schema {} is newer than {ARCHIVE_SCHEMA_VERSION}",
                        meta.schema
                    ));
                }
                if meta.source_digest != checkpoint.source_digest {
                    return CheckpointSourceStatus::Corrupted(
                        "archive metadata source digest does not match the checkpoint".to_string(),
                    );
                }
                if meta.payload_digest != payload_digest {
                    return CheckpointSourceStatus::Corrupted(format!(
                        "archive payload digest {payload_digest} does not match metadata {}",
                        meta.payload_digest
                    ));
                }
                if meta.bytes != payload_bytes.len() {
                    return CheckpointSourceStatus::Corrupted(format!(
                        "archive payload bytes {} do not match metadata {}",
                        payload_bytes.len(),
                        meta.bytes
                    ));
                }
            }
            None if checkpoint.archive_version >= ARCHIVE_SCHEMA_VERSION => {
                return CheckpointSourceStatus::Corrupted(
                    "archive metadata is missing for a current checkpoint".to_string(),
                );
            }
            None => {}
        }
        if checkpoint.archive_version >= ARCHIVE_SCHEMA_VERSION {
            let Some(archive_id) = &checkpoint.archive_id else {
                return CheckpointSourceStatus::Corrupted(
                    "checkpoint archive id is missing".to_string(),
                );
            };
            if archive_id != &checkpoint.source_digest {
                return CheckpointSourceStatus::Corrupted(
                    "checkpoint archive id does not match the entry".to_string(),
                );
            }
            let Some(recorded_digest) = &checkpoint.archive_digest else {
                return CheckpointSourceStatus::Corrupted(
                    "checkpoint archive payload digest is missing".to_string(),
                );
            };
            if recorded_digest != &payload_digest {
                return CheckpointSourceStatus::Corrupted(format!(
                    "checkpoint archive digest {recorded_digest} does not match payload {payload_digest}"
                ));
            }
            let Some(recorded_bytes) = checkpoint.archive_bytes else {
                return CheckpointSourceStatus::Corrupted(
                    "checkpoint archive byte length is missing".to_string(),
                );
            };
            if recorded_bytes != payload_bytes.len() {
                return CheckpointSourceStatus::Corrupted(format!(
                    "checkpoint archive bytes {recorded_bytes} do not match payload {}",
                    payload_bytes.len()
                ));
            }
        } else if let Some(recorded_bytes) = checkpoint.archive_bytes
            && recorded_bytes != payload_bytes.len()
        {
            return CheckpointSourceStatus::Corrupted(format!(
                "legacy checkpoint archive bytes {recorded_bytes} do not match payload {}",
                payload_bytes.len()
            ));
        }
        if let Some(recorded) = self.archive_entry_bytes.get(&checkpoint.source_digest)
            && *recorded != payload_bytes.len()
        {
            return CheckpointSourceStatus::Corrupted(format!(
                "archive byte accounting {} does not match payload {}",
                recorded,
                payload_bytes.len()
            ));
        }
        CheckpointSourceStatus::Valid
    }

    /// The preserved source span for checkpoint `index`, from the archive or a
    /// legacy inline copy (issue #424).
    pub fn checkpoint_source(&self, index: usize) -> Option<&[Message]> {
        let checkpoint = self.checkpoints.get(index)?;
        if checkpoint.source_archived {
            self.archive
                .get(&checkpoint.source_digest)
                .map(Vec::as_slice)
        } else {
            Some(checkpoint.source_span.as_slice())
        }
    }

    /// Bytes currently retained by checkpoint source archives, including legacy
    /// inline spans.
    pub fn archive_bytes(&self) -> usize {
        let archived: usize = self
            .archive
            .values()
            .map(|messages| {
                serde_json::to_vec(messages)
                    .map(|bytes| bytes.len())
                    .unwrap_or(0)
            })
            .sum();
        let inline: usize = self
            .checkpoints
            .iter()
            .filter(|checkpoint| !checkpoint.source_span.is_empty())
            .map(|checkpoint| {
                serde_json::to_vec(&checkpoint.source_span)
                    .map(|bytes| bytes.len())
                    .unwrap_or(0)
            })
            .sum();
        archived + inline
    }

    /// Whether the archive is over its configured budget because the newest
    /// checkpoint is the only recoverable copy (the trade-off is reported, not
    /// hidden).
    pub fn archive_budget_exceeded(&self) -> bool {
        self.archive_bytes() > self.checkpoint_archive_budget
    }

    /// Set the archive and per-checkpoint span budgets (issue #424).
    pub fn with_checkpoint_budgets(mut self, archive_bytes: usize, span_bytes: usize) -> Self {
        self.checkpoint_archive_budget = archive_bytes;
        self.checkpoint_span_budget = span_bytes;
        self
    }

    /// Put one checkpoint, framed in tags, in place of `removed` and ahead of
    /// the retained tail.
    fn replace_span_with_checkpoint(
        &mut self,
        removed: Vec<Message>,
        recent: Vec<Message>,
        summary: &str,
        model: Option<String>,
    ) -> usize {
        let checkpoint_message = Message::User {
            content: Content::Text(render_checkpoint(summary)),
        };
        // Any leading system prompt is instructions, not history: it is kept in
        // front of the checkpoint rather than folded into it.
        let head = system_head_len(&self.messages);
        let source_start = head;
        let source_end = head + removed.len();
        let sections = parse_checkpoint_sections(summary);
        let missing_sections: Vec<String> = CHECKPOINT_SECTIONS
            .iter()
            .filter(|name| !sections.contains_key(**name))
            .map(|name| (*name).to_string())
            .collect();
        let complete = missing_sections.is_empty();
        let coverage = fact_coverage(summary, &removed);
        let coverage_complete = complete && coverage.complete();
        let digest = digest_messages(&removed);
        let payload_bytes = serde_json::to_vec(&removed).unwrap_or_default();
        let span_bytes = payload_bytes.len();
        let payload_digest = digest_bytes(&payload_bytes);
        // Refer the source span once, keyed by digest, instead of copying it
        // into every checkpoint. A span over its budget is explicitly omitted
        // and marked unrecoverable (issue #424).
        let (source_span, source_archived, source_omitted, recoverable) =
            if span_bytes > self.checkpoint_span_budget {
                (Vec::new(), false, true, false)
            } else {
                self.archive
                    .entry(digest.clone())
                    .or_insert_with(|| removed.clone());
                self.archive_entry_bytes.insert(digest.clone(), span_bytes);
                self.archive_entries.insert(
                    digest.clone(),
                    ArchiveEntryMeta {
                        schema: ARCHIVE_SCHEMA_VERSION,
                        source_digest: digest.clone(),
                        payload_digest: payload_digest.clone(),
                        bytes: span_bytes,
                    },
                );
                (Vec::new(), true, false, true)
            };
        let archive_fields = if source_archived {
            (
                Some(digest.clone()),
                ARCHIVE_SCHEMA_VERSION,
                Some(payload_digest),
                Some(span_bytes),
            )
        } else {
            (None, 0, None, None)
        };
        let record = Checkpoint {
            model,
            created_at: current_timestamp(),
            source_start,
            source_end,
            source_digest: digest,
            source_span,
            retained_tail: recent.clone(),
            head: self.messages[..head].to_vec(),
            summary: summary.to_string(),
            sections,
            missing_sections,
            complete,
            source_archived,
            source_omitted,
            recoverable,
            archive_id: archive_fields.0,
            archive_version: archive_fields.1,
            archive_digest: archive_fields.2,
            archive_bytes: archive_fields.3,
            facts: coverage.facts,
            missing_facts: coverage.missing,
            inconclusive_facts: coverage.inconclusive,
            unsupported_claims: coverage.unsupported,
            coverage_complete,
        };
        let mut compacted: Vec<Message> = self.messages[..head].to_vec();
        compacted.push(checkpoint_message);
        compacted.extend(recent);
        self.messages = compacted;
        // Bound the archive so a long session cannot grow without limit; the
        // newest checkpoints are the ones a rebuild is likely to need.
        self.checkpoints.push(record);
        self.prune_checkpoints();

        match &mut self.context {
            JsonValue::Object(map) => {
                map.insert(
                    "compacted_summary".to_string(),
                    JsonValue::String(summary.to_string()),
                );
            }
            ctx if !ctx.is_null() => {
                self.context = serde_json::json!({
                    "compacted_summary": summary,
                    "previous_context": ctx.clone(),
                });
            }
            _ => {
                self.context = serde_json::json!({"compacted_summary": summary});
            }
        }
        self.update_metadata();
        removed.len()
    }

    /// Retain at most eight checkpoints and the configured archive bytes,
    /// evicting oldest first. The newest checkpoint is never evicted, so the
    /// only recoverable copy of the most recent fold is preserved (issue #424).
    fn prune_checkpoints(&mut self) {
        while self.checkpoints.len() > 8 {
            let oldest = self.checkpoints.remove(0);
            self.drop_archive_if_unreferenced(&oldest);
        }
        while self.archive_bytes() > self.checkpoint_archive_budget && self.checkpoints.len() > 1 {
            let oldest = self.checkpoints.remove(0);
            self.drop_archive_if_unreferenced(&oldest);
        }
    }

    /// Drop an archived span once no surviving checkpoint references it.
    fn drop_archive_if_unreferenced(&mut self, checkpoint: &Checkpoint) {
        if !self
            .checkpoints
            .iter()
            .any(|other| other.source_digest == checkpoint.source_digest)
        {
            self.archive.remove(&checkpoint.source_digest);
            self.archive_entry_bytes.remove(&checkpoint.source_digest);
            self.archive_entries.remove(&checkpoint.source_digest);
        }
    }

    /// Summarize all but the most recent `keep_recent` messages and prepend a summary.
    ///
    /// This is the MECHANICAL path: the summary is a bounded rendering of the
    /// dropped messages, not a model-written checkpoint, and it prepends a
    /// system message rather than replacing the span with a user one. It backs
    /// the automatic pre-send trim and the mid-turn ceiling, where a request
    /// must be made to fit without a second model call.
    ///
    /// The split is the same safe selection the checkpoint path uses: a leading
    /// system prompt is never folded, and the cut never lands between an
    /// assistant tool call and its result. The summary's own budget goes to the
    /// span's intent and newest work, never to the host context in front of it.
    pub fn compact(&mut self, keep_recent: usize, max_summary_chars: usize) {
        let Some((removed, recent)) = self.split_for_compaction(keep_recent) else {
            return;
        };
        // The system prompt at the head stays where it is; the mechanical
        // summary follows it.
        let head = system_head_len(&self.messages);

        let summary_text = mechanical_summary(&removed, max_summary_chars);
        let summary = if summary_text.is_empty() {
            "Prior conversation history has been compacted.".to_string()
        } else {
            format!("Prior conversation history has been compacted. Summary: {summary_text}")
        };

        let summary_message = Message::system(summary.clone());
        let mut compacted: Vec<Message> = self.messages[..head].to_vec();
        compacted.push(summary_message);
        compacted.extend(recent);
        self.messages = compacted;

        match &mut self.context {
            JsonValue::Object(map) => {
                map.insert("compacted_summary".to_string(), JsonValue::String(summary));
            }
            ctx if !ctx.is_null() => {
                self.context = serde_json::json!({
                    "compacted_summary": summary.clone(),
                    "previous_context": ctx.clone(),
                });
            }
            _ => {
                self.context = serde_json::json!({"compacted_summary": summary.clone()});
            }
        }
        self.update_metadata();
    }
}

/// The marker a mechanical summary puts where it omitted the span's middle.
///
/// The mechanical path makes no model call, so its summary is the span itself,
/// bounded. Unlike the checkpoint instruction's marker, this text is read by
/// the model continuing the turn, not by a summarizer.
pub const MECHANICAL_OMISSION: &str = "[... the middle of the compacted history was omitted ...]";

/// Render the mechanical summary for one folded span.
///
/// The budget goes to the span's INTENT and to its newest work. The host
/// injects its per-turn context - the runtime snapshot, the time context and
/// the workspace instructions - as a leading run of `Developer` rows ahead of
/// the conversation. A head-only truncation spent every summary character on
/// that context, so the reader's request, the first `User` row behind it, was
/// folded away without ever reaching the summary, and the model went on with a
/// "summary" that no longer said what it had been asked to do. Skipping the
/// leading run starts the head slice at the history the summary exists to
/// carry; the tail slice keeps the newest work.
///
/// Characters, not bytes, are the unit: the cap is a character budget, and a
/// CJK span must not be cut mid-code-point.
fn mechanical_summary(span: &[Message], max_chars: usize) -> String {
    let requests = render_carried_requests(span);
    // The requests are half of what the model needs back, so when they are
    // carried the traffic keeps half the cap; a request-free span still spends
    // the whole cap on traffic.
    let traffic_cap = if requests.is_some() {
        max_chars / 2
    } else {
        max_chars
    };
    let conversation = mechanical_conversation(span, traffic_cap);
    match (requests, conversation.is_empty()) {
        (Some(requests), true) => requests,
        (Some(requests), false) => format!("{requests}\n{conversation}"),
        (None, _) => conversation,
    }
}

/// The traffic half of a mechanical summary: what happened, bounded.
///
/// User rows are deliberately absent: every one of them is carried verbatim by
/// render_carried_requests, ahead of this text, so the character budget can
/// never cut a request. This slice spends what is left on the head and the tail
/// of the assistant/tool traffic, and says where it cut.
fn mechanical_conversation(span: &[Message], max_chars: usize) -> String {
    // The leading developer run is host context, not history. It is
    // regenerated for the next request, so it must not eat the budget.
    let mut start = 0;
    while matches!(span.get(start), Some(Message::Developer { .. })) {
        start += 1;
    }
    // A span that is ALL host context keeps it: an empty summary would say
    // nothing at all about what was folded.
    let start = if start == span.len() { 0 } else { start };
    let whole = strip_carried_requests(
        &span[start..]
            .iter()
            .filter(|message| !matches!(message, Message::User { .. }))
            .map(render_mechanical_message)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
    );
    if max_chars == 0 {
        return String::new();
    }
    if whole.chars().count() <= max_chars {
        return whole;
    }
    let marker = MECHANICAL_OMISSION.chars().count() + 2;
    let content = max_chars.saturating_sub(marker);
    if content == 0 {
        return MECHANICAL_OMISSION.to_string();
    }
    let head_budget = content / 2;
    let tail_budget = content - head_budget;
    let head: String = whole.chars().take(head_budget).collect();
    let total = whole.chars().count();
    let tail: String = whole
        .chars()
        .skip(total.saturating_sub(tail_budget))
        .collect();
    if tail.is_empty() {
        format!("{head}\n{MECHANICAL_OMISSION}")
    } else {
        format!("{head}\n{MECHANICAL_OMISSION}\n{tail}")
    }
}

/// Remove carried-requests blocks from rendered history.
///
/// The bullets are re-emitted at the head of the new summary, so leaving an old
/// block in the traffic slice would spend the budget on it twice and could cut
/// the very requests it lists.
fn strip_carried_requests(text: &str) -> String {
    let open = "<carried-requests>";
    let close = "</carried-requests>";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let after = &rest[start + open.len()..];
        match after.find(close) {
            Some(end) => rest = &after[end + close.len()..],
            None => rest = "",
        }
    }
    out.push_str(rest);
    out
}

/// Render one folded message the way the mechanical summary reads it.
///
/// Unlike the checkpoint renderer, this text is the folded history as the model
/// itself reads it, so a tool call keeps its arguments in one legible line.
fn render_mechanical_message(message: &Message) -> String {
    match message {
        Message::System { content } => content.clone(),
        Message::Developer { content } => format!("[developer] {content}"),
        Message::User { content } => content_to_summary_string(content),
        Message::Assistant { content } => content.clone(),
        // Raw reasoning stays out of the mechanical summary too.
        Message::AssistantReasoning { .. } => String::new(),
        Message::AssistantToolCall { name, args, .. } => format!("Tool call {name}: {args}"),
        Message::ToolResult { content, .. } => content.clone(),
    }
}

/// Rough token estimate for `text`: ASCII averages ~4 characters per token,
/// while CJK and other non-ASCII characters average closer to one each.
///
/// The estimate intentionally runs a little high so a budget trips before the
/// provider rejects the request. It is a heuristic for [`ContextBudget`],
/// not a billing-grade count.
pub fn estimate_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut other = 0usize;
    for c in text.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    if ascii + other == 0 {
        0
    } else {
        ascii.div_ceil(4) + other
    }
}

/// Character counts backing a token estimate without materializing the text.
#[derive(Default)]
struct CharCounts {
    ascii: usize,
    other: usize,
}

impl CharCounts {
    fn add(&mut self, text: &str) {
        for c in text.chars() {
            if c.is_ascii() {
                self.ascii += 1;
            } else {
                self.other += 1;
            }
        }
    }

    fn tokens(&self) -> usize {
        if self.ascii + self.other == 0 {
            0
        } else {
            self.ascii.div_ceil(4) + self.other
        }
    }
}

impl std::fmt::Write for CharCounts {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.add(s);
        Ok(())
    }
}

/// Token estimate for a [`Content`] without joining its text parts.
///
/// [`content_to_summary_string`] joins text parts with a single space; this
/// mirrors that join by counting one extra ASCII separator per boundary, so
/// the estimate is identical without allocating the joined string.
fn estimate_content_tokens(content: &Content) -> usize {
    match content {
        Content::Text(text) => estimate_tokens(text),
        Content::Parts(parts) => {
            let mut counts = CharCounts::default();
            let mut texts = 0usize;
            for part in parts {
                if let ContentPart::Text { text } = part {
                    counts.add(text);
                    texts += 1;
                }
            }
            if texts == 0 {
                return 0;
            }
            // The separators `content_to_summary_string` inserts between parts.
            counts.ascii += texts - 1;
            counts.tokens()
        }
    }
}

/// What changed when a [`ContextBudget`] trimmed a session's outgoing context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionReport {
    /// Estimated prompt tokens before compaction.
    pub before_tokens: usize,
    /// Estimated prompt tokens after compaction.
    pub after_tokens: usize,
    /// How many messages were folded into the summary before the turn.
    pub dropped_messages: usize,
}

/// Send-side context budget: when the estimated outgoing prompt would exceed
/// `max_tokens`, the oldest messages are compacted before the turn starts.
///
/// `max_tokens == 0` disables compaction entirely. [`AgentSession::compact`]
/// folds dropped messages into one summary system message while callers keep
/// their full transcript, so the budget is re-applied deterministically on
/// every turn from the same history — nothing is ever destroyed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    /// Token ceiling for the estimated outgoing prompt (0 = never compact).
    pub max_tokens: usize,
    /// Most recent messages kept verbatim after compaction.
    pub keep_recent: usize,
    /// Cap on the mechanical summary that replaces dropped messages.
    pub max_summary_chars: usize,
}

impl Default for ContextBudget {
    fn default() -> Self {
        Self {
            max_tokens: 32_768,
            keep_recent: 8,
            max_summary_chars: 4_096,
        }
    }
}

impl ContextBudget {
    /// A budget with the given token ceiling and default trimming policy.
    pub fn with_max_tokens(max_tokens: usize) -> Self {
        Self {
            max_tokens,
            ..Self::default()
        }
    }

    /// Estimate the tokens a session's messages contribute to the next prompt.
    pub fn estimate_session(&self, session: &AgentSession) -> usize {
        session
            .messages()
            .iter()
            .map(|msg| {
                // Estimate over borrowed text: this runs on every turn, and a
                // history full of tool results must not be copied just to be
                // measured.
                let body = match msg {
                    Message::System { content } | Message::Developer { content } => {
                        estimate_tokens(content)
                    }
                    Message::User { content } => estimate_content_tokens(content),
                    Message::Assistant { content } => estimate_tokens(content),
                    Message::AssistantReasoning {
                        content,
                        provider_state,
                    } => {
                        estimate_tokens(content)
                            + provider_state
                                .as_ref()
                                .map_or(0, |state| estimate_tokens(&state.payload.to_string()))
                    }
                    Message::AssistantToolCall { name, args, .. } => {
                        let mut counts = CharCounts::default();
                        let _ =
                            std::fmt::Write::write_fmt(&mut counts, format_args!("{name} {args}"));
                        counts.tokens()
                    }
                    Message::ToolResult { content, .. } => estimate_tokens(content),
                };
                // +4 per message covers role framing and message delimiters.
                body + 4
            })
            .sum()
    }

    /// Whether the next send would exceed the budget.
    pub fn needs_compaction(&self, session: &AgentSession) -> bool {
        self.max_tokens > 0 && self.estimate_session(session) > self.max_tokens
    }

    /// Compact `session` when it is over budget, reporting what changed.
    ///
    /// Returns `None` when the budget is disabled, the session already fits,
    /// or trimming had nothing left to remove (the process always converges:
    /// each pass reduces the message count toward `keep_recent`).
    pub fn apply(&self, session: &mut AgentSession) -> Option<CompactionReport> {
        if !self.needs_compaction(session) {
            return None;
        }
        let before_messages = session.messages().len();
        let before_tokens = self.estimate_session(session);
        session.compact(self.keep_recent, self.max_summary_chars);
        let after_messages = session.messages().len();
        // Net-shrink gate: `compact` leaves the session unchanged when there
        // is nothing left to trim, so repeated applications converge.
        if after_messages >= before_messages {
            return None;
        }
        Some(CompactionReport {
            before_tokens,
            after_tokens: self.estimate_session(session),
            // Everything folded into the summary system message, which is the
            // one new message compact() inserts.
            dropped_messages: before_messages + 1 - after_messages,
        })
    }
}

impl Default for AgentSession {
    fn default() -> Self {
        Self::new()
    }
}

impl ReactSession for AgentSession {
    fn push(&mut self, msg: Message) {
        self.messages.push(msg);
        self.update_metadata();
    }

    fn history(&self) -> Option<&[Message]> {
        Some(&self.messages)
    }

    fn estimate_tokens(&self) -> Option<usize> {
        Some(self.messages.iter().map(estimate_message_tokens).sum())
    }

    fn compact_mechanical(&mut self, keep_recent: usize, max_summary_chars: usize) -> bool {
        let before = self.estimate_tokens().unwrap_or(0);
        self.compact(keep_recent, max_summary_chars);
        self.estimate_tokens().is_some_and(|after| after < before)
    }

    /// Fold repeated tool results out of the request (issue #465).
    ///
    /// A conversation that reads the same file, lists the same directory or
    /// re-runs the same command carries each identical body again in every
    /// later request. The session keeps the newest copy and replaces the older
    /// ones with a stub naming it, so the request loses the duplicate bytes
    /// while every call and its answer stay paired and in order. The transcript
    /// the reader sees is not this list: it is the host's own rows.
    fn age_context(&mut self, policy: &react::llm::AgeingPolicy) -> react::llm::AgeingReport {
        // Three passes over one rule: a body the request does not need to carry
        // again leaves, and every message keeps its place, its pairing and its
        // framing. Results and tool schemas arrive as tool-result bodies, skills
        // as the `<skill_content>` block a `/name` gesture attaches to a
        // message. The first two folds are unconditional - a duplicate is
        // information the request already has. The third ages a skill body the
        // conversation stopped using, which only a policy asks for.
        let mut report = react::llm::fold_duplicate_results(&mut self.messages, policy);
        let skills = react::llm::fold_duplicate_skill_bodies(&mut self.messages, policy);
        report.folded += skills.folded;
        report.bytes_before += skills.bytes_before;
        report.bytes_after += skills.bytes_after;
        let idle = react::llm::age_idle_skill_bodies(&mut self.messages, policy);
        report.folded += idle.folded;
        report.bytes_before += idle.bytes_before;
        report.bytes_after += idle.bytes_after;
        if report.changed() {
            self.update_metadata();
        }
        report
    }

    fn clear_reasoning(&mut self) {
        // Reasoning is turn-local: a tool loop replays it inside the turn,
        // never to a later turn. Keeping the transcript's display rows is the
        // host's job; the session the engine reads must not carry them.
        self.messages
            .retain(|message| !matches!(message, Message::AssistantReasoning { .. }));
        self.update_metadata();
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// AgentReactContext holds tools, skills, rules, and instructions for the ReAct engine.
/// Implements ReactContext trait for integration with the react crate.
/// Tools, skills, rules, and instructions for one ReAct run.
#[derive(Debug, Clone, Default)]
pub struct AgentReactContext {
    /// Identifier for the session this context belongs to.
    pub session_id: String,
    /// Tools offered to the model.
    pub tools: Vec<LlmTool>,
    /// Skills offered to the model.
    pub skills: Vec<Skill>,
    /// Rules constraining the model.
    pub rules: Vec<Rule>,
    /// Extra instructions prepended to the prompt.
    pub instructions: Vec<Instruction>,
}

impl AgentReactContext {
    /// Create an empty context for `session_id`.
    pub fn new(session_id: String) -> Self {
        Self {
            session_id,
            tools: Vec::new(),
            skills: Vec::new(),
            rules: Vec::new(),
            instructions: Vec::new(),
        }
    }

    /// Replace the tool list.
    pub fn with_tools(mut self, tools: Vec<LlmTool>) -> Self {
        self.tools = tools;
        self
    }

    /// Replace the skill list.
    pub fn with_skills(mut self, skills: Vec<Skill>) -> Self {
        self.skills = skills;
        self
    }

    /// Replace this task's activated-skill instruction block.
    ///
    /// Only one dynamic skill block exists per task: the runtime composes the
    /// selected set (dependency-first, deduplicated, within budget) and the
    /// block is replaced rather than appended. Static instructions are never
    /// touched.
    pub fn set_skill_instructions(&mut self, instructions: String) {
        self.clear_skill_instructions();
        if instructions.trim().is_empty() {
            return;
        }
        self.instructions.push(Instruction {
            instruction: instructions,
            description: "Activated skill instructions for this task".to_string(),
            name: "skill:active".to_string(),
            dependon: None,
        });
    }

    /// Drop the task's activated-skill block.
    pub fn clear_skill_instructions(&mut self) {
        self.instructions
            .retain(|instruction| !instruction.name.starts_with("skill:"));
    }
}

impl ReactContext for AgentReactContext {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn skills(&self) -> Option<&[Skill]> {
        if self.skills.is_empty() {
            None
        } else {
            Some(&self.skills)
        }
    }

    fn tools(&self) -> Option<&[LlmTool]> {
        if self.tools.is_empty() {
            None
        } else {
            Some(&self.tools)
        }
    }

    fn rules(&self) -> Option<&[Rule]> {
        if self.rules.is_empty() {
            None
        } else {
            Some(&self.rules)
        }
    }

    fn instructions(&self) -> Option<&[Instruction]> {
        if self.instructions.is_empty() {
            None
        } else {
            Some(&self.instructions)
        }
    }

    fn add_tool(&mut self, tool: LlmTool) {
        if self.tools.iter().any(|t| t.name == tool.name) {
            return;
        }
        self.tools.push(tool);
    }

    /// Drop a definition discovery revealed and the model never called (issue
    /// #465). The tool stays registered and callable, and `find_tool` still
    /// reports it; the next turn's array is derived from the agent's policy
    /// again, so nothing is lost across the turn boundary either.
    fn remove_tool(&mut self, name: &str) {
        self.tools.retain(|tool| tool.name != name);
    }

    fn notify_request(&self, _req: &ReactLlmRequest) {}
    fn notify_response(&self, _resp: &ReactLlmResponse) {}
    fn notify_error(&self, _err: &react::llm::LlmError) {}
    fn on_chunk(&self, _chunk: &str) {}
    fn on_chunk_callback(&self) -> Option<react::llm::ChunkCallback> {
        None
    }
}

/// The largest number of messages one running turn keeps queued for its next
/// step.
///
/// The bound exists so a host that steers faster than the model steps cannot
/// grow the turn without limit, but it must not be a product limit: a reader
/// can queue a whole message list and steer it in one gesture, so this is a
/// guard well above any queue a person builds between two steps. The
/// reference's inbox is bounded by the session rather than by a constant.
pub const MAX_STEER_DEPTH: usize = 64;

/// One host message waiting for a running turn's next step.
///
/// The content is what the model receives - it is appended as a user turn at
/// the point the step begins - and the ticket is the host's identity for the
/// message, reported back when the step takes it.
#[derive(Debug, Clone)]
pub struct SteerMessage {
    /// What the model receives as a user turn.
    pub content: Content,
    /// The host's identity for this message.
    pub ticket: u64,
}

#[derive(Default)]
struct SteerState {
    queue: VecDeque<SteerMessage>,
    sink: Option<Arc<dyn Fn(u64) + Send + Sync>>,
}

/// A bounded mailbox between the host and a RUNNING turn.
///
/// The reference's `Agent::steer` puts a message on the session's next-step
/// inbox and the loop takes it before deriving its next request. The BOS engine
/// exposes the same point as `ReActApp::before_llm_call`, which runs at the top
/// of every ReAct step (both the blocking and the streaming loop); this mailbox
/// is what that hook drains.
///
/// It is a mailbox and not a session message because a message pushed while a
/// request is in flight must not appear in THAT request: the drain happens
/// before the next step derives its request, so the message lands in the next
/// request and is recorded in the session at the point it was taken.
#[derive(Default)]
pub struct SteerMailbox {
    state: Mutex<SteerState>,
}

impl SteerMailbox {
    /// An empty mailbox.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue one message for the next step.
    ///
    /// Returns false - and queues nothing - when the mailbox already holds
    /// [`MAX_STEER_DEPTH`] messages.
    pub fn push(&self, message: SteerMessage) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.queue.len() >= MAX_STEER_DEPTH {
            return false;
        }
        state.queue.push_back(message);
        true
    }

    /// Take every queued message, oldest first.
    ///
    /// The sink, when one is installed, is told every ticket after the queue is
    /// empty and outside the lock: a sink that calls back into the mailbox (or a
    /// host that steers again from it) cannot deadlock the drain.
    pub fn take(&self) -> Vec<SteerMessage> {
        let (messages, sink) = {
            let mut state = self.state.lock().unwrap();
            (
                state.queue.drain(..).collect::<Vec<_>>(),
                state.sink.clone(),
            )
        };
        if let Some(sink) = sink {
            for message in &messages {
                sink(message.ticket);
            }
        }
        messages
    }

    /// Drop every queued message and return its ticket, oldest first.
    ///
    /// The host calls this when a turn ends before reaching another step: the
    /// model never saw those messages, so they go back to the host's queue
    /// instead of being lost with the turn.
    pub fn withdraw(&self) -> Vec<u64> {
        let mut state = self.state.lock().unwrap();
        state
            .queue
            .drain(..)
            .map(|message| message.ticket)
            .collect()
    }

    /// How many messages wait for the next step.
    pub fn depth(&self) -> usize {
        self.state.lock().unwrap().queue.len()
    }

    /// Install, or clear with `None`, the callback told each ticket as a step
    /// takes it.
    pub fn set_sink(&self, sink: Option<Arc<dyn Fn(u64) + Send + Sync>>) {
        self.state.lock().unwrap().sink = sink;
    }
}

/// AgentReActApp integrates the Agent's hooks, plugins, and configuration with the ReAct engine.
/// This allows the agent to intercept and react to events during the ReAct loop.
#[derive(Default)]
pub struct AgentReActApp {
    hooks: Arc<HookRegistry>,
    plugins: Arc<PluginRegistry>,
    agent_name: String,
    steers: Option<Arc<SteerMailbox>>,
    /// The generation-policy pipeline, when the agent mounted one (issue #466).
    generation_policy: Option<Arc<crate::agent::generation::GenerationPipeline>>,
}

impl AgentReActApp {
    /// Create an app bridging `hooks` and `plugins` into the ReAct loop.
    pub fn new(hooks: Arc<HookRegistry>, plugins: Arc<PluginRegistry>, agent_name: String) -> Self {
        Self {
            hooks,
            plugins,
            agent_name,
            steers: None,
            generation_policy: None,
        }
    }

    /// Attach the generation-policy pipeline this app consults on the
    /// `before_llm_call` seam (issue #466).
    ///
    /// An app built by [`AgentReActApp::new`] alone consults no policy and
    /// behaves exactly as it did before this seam existed.
    pub fn with_generation_policy(
        mut self,
        pipeline: Arc<crate::agent::generation::GenerationPipeline>,
    ) -> Self {
        self.generation_policy = Some(pipeline);
        self
    }

    /// Attach the mailbox this app drains at the top of every step.
    ///
    /// An app built by [`AgentReActApp::new`] alone drains nothing and behaves
    /// exactly as it did before steering existed.
    pub fn with_steers(mut self, steers: Arc<SteerMailbox>) -> Self {
        self.steers = Some(steers);
        self
    }
}

/// Generate the id that joins a model request to its HTTP exchange.
fn next_request_id() -> String {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    format!(
        "req-{millis}-{}",
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// Plain text of a message content value, with binaries named rather than
/// embedded (a hook must not copy an image into an event).
fn content_text(content: &Content) -> String {
    match content {
        Content::Text(text) => text.clone(),
        Content::Parts(parts) => parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => text.clone(),
                ContentPart::Binary { .. } => "[binary]".to_string(),
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// The bounded message summary a model hook receives.
fn message_traces(session: &AgentSession) -> String {
    let mut traces = Vec::new();
    if let Some(history) = session.history() {
        for message in history.iter().rev().take(48).rev() {
            let (role, body) = match message {
                Message::System { content } => ("system", content.clone()),
                Message::Developer { content } => ("developer", content.clone()),
                Message::User { content } => ("user", content_text(content)),
                Message::Assistant { content } => ("assistant", content.clone()),
                Message::AssistantReasoning { content, .. } => ("reasoning", content.clone()),
                Message::AssistantToolCall { name, args, .. } => {
                    ("tool_call", format!("{name} {args}"))
                }
                Message::ToolResult { content, .. } => ("tool_result", content.clone()),
            };
            traces.push(json!({
                "role": role,
                "bytes": body.len(),
                "preview": body.chars().take(512).collect::<String>(),
            }));
        }
    }
    json!(traces).to_string()
}

fn request_context(req: &ReactLlmRequest, messages: &str) -> String {
    let messages = serde_json::from_str::<JsonValue>(messages).unwrap_or_else(|_| json!([]));
    json!({
        "request_id": req.request_id,
        "model": req.model,
        "api_mode": req.api_mode.as_str(),
        "temperature": req.temperature,
        "max_tokens": req.max_tokens,
        "prompt_bytes": content_text(&req.input).len(),
        "messages": messages,
    })
    .to_string()
}

fn response_context(response: &ReactLlmResponse) -> String {
    let usage = response.usage();
    json!({
        "response_type": "react",
        "usage": usage.map(|usage| json!({
            "prompt_tokens": usage.prompt_tokens,
            "completion_tokens": usage.completion_tokens,
            "total_tokens": usage.total_tokens,
        })),
    })
    .to_string()
}

impl ReActApp for AgentReActApp {
    type Session = AgentSession;
    type Context = AgentReactContext;

    fn name(&self) -> &str {
        &self.agent_name
    }

    /// A steered message extends the turn instead of waiting for the next one.
    ///
    /// The engine asks this before it closes a step with no tool call. The
    /// reference's loop does the same with `inbox.nextStep.length`: the turn
    /// stays open, the next `before_llm_call` appends the message, and the
    /// model answers it inside the SAME turn. Nothing is taken here - this is
    /// only the keep-open decision, so a message pushed at the same instant
    /// cannot be dropped by an answer that never reaches a step.
    fn has_pending_step_input(&self) -> bool {
        self.steers
            .as_ref()
            .is_some_and(|steers| steers.depth() > 0)
    }

    #[allow(refining_impl_trait)]
    fn before_llm_call(
        &self,
        req: &mut ReactLlmRequest,
        session: &mut Self::Session,
        _context: &mut Self::Context,
    ) -> impl Future<Output = react::runtime::HookDecision> + Send {
        // The host's steered messages become user turns HERE, at the top of the
        // step and before the request is derived: a message pushed while the
        // previous request streamed is carried by THIS request, and one pushed
        // while this request streams waits for the next. This is the engine's
        // equivalent of the reference's next-step inbox, and it runs through
        // the same BeforeLlmCall hook a turn's own input passes, so any host
        // policy on that hook sees the step either way.
        if let Some(steers) = &self.steers {
            for message in steers.take() {
                session.push(Message::user(message.content));
            }
        }
        let agent_name = self.agent_name.clone();
        let hooks = self.hooks.clone();
        let plugins = self.plugins.clone();
        let generation_policy = self.generation_policy.clone();
        let messages = message_traces(session);
        let request_id = next_request_id();
        req.request_id = Some(request_id.clone());
        async move {
            if plugins.has_plugins() {
                let wrapper = crate::agent::plugin::LlmRequestWrapper::new(&*req);
                if let Some(modified) = plugins.on_llm_request(wrapper).await {
                    req.model = modified.model;
                    req.input = modified.input;
                    req.temperature = modified.temperature;
                    req.max_tokens = modified.max_tokens;
                    req.top_p = modified.top_p;
                    req.top_k = modified.top_k;
                }
            }
            // Issue #466: the generation-policy round runs HERE, on the one seam
            // where a request can still be changed, after every plugin has had
            // its say - so it observes the values that will actually be sent.
            // In the shipped modes it only records; the request is not touched,
            // which is why Observe cannot alter a call. Off never enters here.
            if let Some(pipeline) = generation_policy.as_ref()
                && pipeline.mode().is_active()
            {
                let facts = crate::agent::generation::RequestFacts {
                    allowed: crate::agent::generation::Param::ALL.into_iter().collect(),
                    history_messages: messages.len(),
                    // The host does not version its configuration yet, so 0
                    // means "unversioned" and the record says so.
                    config_version: 0,
                    ..Default::default()
                };
                let policy_context =
                    crate::agent::generation::PolicyContext::read(req, &agent_name, &facts);
                pipeline.observe(&policy_context);
            }
            let mut ctx = crate::agent::hooks::HookContext::new(&agent_name);
            ctx.set("model", &req.model);
            ctx.set("request_id", &request_id);
            ctx.set("request", request_context(req, &messages));
            hooks
                .trigger(crate::agent::hooks::HookEvent::BeforeLlmCall, ctx)
                .await
        }
    }

    #[allow(refining_impl_trait)]
    fn after_llm_response(
        &self,
        response: &mut ReactLlmResponse,
        request_id: Option<&str>,
        _session: &mut Self::Session,
        _context: &mut Self::Context,
    ) -> impl Future<Output = ()> + Send {
        let agent_name = self.agent_name.clone();
        let hooks = self.hooks.clone();
        let plugins = self.plugins.clone();
        let request_id = request_id.map(str::to_string);
        async move {
            if plugins.has_plugins() {
                let wrapper = crate::agent::plugin::LlmResponseWrapper::new(&*response);
                if let Some(modified) = plugins.on_llm_response(wrapper).await {
                    *response = modified.into_response();
                }
            }
            let mut ctx = crate::agent::hooks::HookContext::new(&agent_name);
            if let Some(request_id) = request_id.as_deref() {
                ctx.set("request_id", request_id);
            }
            ctx.set("response_type", "react");
            ctx.set("response", response_context(response));
            let _ = hooks
                .trigger(crate::agent::hooks::HookEvent::AfterLlmCall, ctx)
                .await;
        }
    }

    #[allow(refining_impl_trait)]
    fn after_llm_response_step(
        &self,
        response_text: &str,
        had_tool_call: bool,
        request_id: Option<&str>,
        _session: &mut Self::Session,
        _context: &mut Self::Context,
    ) -> impl Future<Output = ()> + Send {
        let agent_name = self.agent_name.clone();
        let hooks = self.hooks.clone();
        let request_id = request_id.map(str::to_string);
        let response_text = response_text.to_string();
        async move {
            let mut ctx = crate::agent::hooks::HookContext::new(&agent_name);
            if let Some(request_id) = request_id.as_deref() {
                ctx.set("request_id", request_id);
            }
            ctx.set("response_type", "stream");
            ctx.set("response_bytes", response_text.len().to_string());
            ctx.set("response_text", &response_text);
            ctx.set("had_tool_call", had_tool_call.to_string());
            let _ = hooks
                .trigger(crate::agent::hooks::HookEvent::AfterLlmCall, ctx)
                .await;
        }
    }

    #[allow(refining_impl_trait)]
    fn before_tool_call(
        &self,
        tool_name: &str,
        args: &mut JsonValue,
        call_id: &str,
        _session: &mut Self::Session,
        _context: &mut Self::Context,
    ) -> impl Future<Output = react::runtime::HookDecision> + Send {
        let agent_name = self.agent_name.clone();
        let hooks = self.hooks.clone();
        let tool_name = tool_name.to_string();
        let call_id = call_id.to_string();
        let plugins = self.plugins.clone();
        async move {
            if plugins.has_plugins() {
                let wrapper =
                    crate::agent::plugin::ToolCallWrapper::new(&tool_name, args.clone(), None);
                if let Some(modified) = plugins.on_tool_call(wrapper).await {
                    *args = modified.args;
                }
            }
            // Serializing the arguments is only worth it when a hook reads
            // them; tool calls happen on every step of the ReAct loop.
            if !hooks.has_hooks(&crate::agent::hooks::HookEvent::BeforeToolCall) {
                return react::runtime::HookDecision::Continue;
            }
            let mut ctx = crate::agent::hooks::HookContext::new(&agent_name);
            ctx.set("tool_name", &tool_name);
            ctx.set("call_id", &call_id);
            ctx.set("tool_args", args.to_string());
            hooks
                .trigger(crate::agent::hooks::HookEvent::BeforeToolCall, ctx)
                .await
        }
    }

    #[allow(refining_impl_trait)]
    fn after_tool_result(
        &self,
        tool_name: &str,
        result: &mut Result<JsonValue, ReactError>,
        call_id: &str,
        _session: &mut Self::Session,
        context: &mut Self::Context,
    ) -> impl Future<Output = react::runtime::HookDecision> + Send {
        // A successful skill load already went through the task-scoped
        // runtime, which planned, verified and composed the selected set. The
        // block belongs in the request's instruction section, not in the
        // transcript: a later task must not inherit it. The tool result keeps
        // a short acknowledgement so the call still has an answer.
        if tool_name == "load_skill"
            && let Ok(value) = result
            && value.get("error").is_none()
            && let Some(instructions) = value.get("instructions").and_then(|text| text.as_str())
        {
            let instructions = instructions.to_string();
            if !instructions.is_empty() {
                context.set_skill_instructions(instructions);
                if let Some(object) = value.as_object_mut() {
                    object.insert(
                        "instructions".to_string(),
                        serde_json::json!(
                            "The skill instructions are in the system prompt for this task."
                        ),
                    );
                    object.insert(
                        "instructions_in_context".to_string(),
                        serde_json::json!(true),
                    );
                }
            }
        }
        let agent_name = self.agent_name.clone();
        let hooks = self.hooks.clone();
        let tool_name = tool_name.to_string();
        let call_id = call_id.to_string();
        let plugins = self.plugins.clone();
        async move {
            if plugins.has_plugins() {
                let tool_result = match &*result {
                    Ok(v) => crate::agent::plugin::ToolResultWrapper::new(v.clone()),
                    Err(e) => crate::agent::plugin::ToolResultWrapper {
                        result: serde_json::Value::Null,
                        success: false,
                        error: Some(e.to_string()),
                        metadata: std::collections::HashMap::new(),
                    },
                };
                if let Some(modified) = plugins.on_tool_result(tool_result).await {
                    if modified.success {
                        *result = Ok(modified.result);
                    } else if result.is_ok() {
                        // A plugin may turn a success into a failure, but it has
                        // no class to give it. When the engine already holds a
                        // classified failure, keep that error: replacing it with
                        // the wrapper's rendered string stacked a "Tool error:"
                        // prefix and flattened every class to `internal`.
                        *result = Err(ReactError::ToolError(
                            modified.error.unwrap_or_else(|| "Plugin error".to_string()),
                        ));
                    }
                }
            }
            if !hooks.has_hooks(&crate::agent::hooks::HookEvent::AfterToolCall) {
                return react::runtime::HookDecision::Continue;
            }
            // Tool results can be large; only render them into the hook
            // context when a hook is actually registered.
            let result_text = result.as_ref().map(|v| v.to_string()).unwrap_or_default();
            let mut ctx = crate::agent::hooks::HookContext::new(&agent_name);
            ctx.set("tool_name", &tool_name);
            ctx.set("call_id", &call_id);
            ctx.set("tool_result", &result_text);
            hooks
                .trigger(crate::agent::hooks::HookEvent::AfterToolCall, ctx)
                .await
        }
    }

    #[allow(refining_impl_trait)]
    fn on_thought(
        &self,
        thought: &str,
        _session: &mut Self::Session,
        _context: &mut Self::Context,
    ) -> impl Future<Output = ()> + Send {
        let agent_name = self.agent_name.clone();
        let hooks = self.hooks.clone();
        let thought = thought.to_string();
        async move {
            let mut ctx = crate::agent::hooks::HookContext::new(&agent_name);
            ctx.set("thought", &thought);
            let _ = hooks
                .trigger(crate::agent::hooks::HookEvent::OnMessage, ctx)
                .await;
        }
    }

    #[allow(refining_impl_trait)]
    fn on_final_answer(
        &self,
        answer: &str,
        _session: &mut Self::Session,
        context: &mut Self::Context,
    ) -> impl Future<Output = ()> + Send {
        // A finished task releases its skill block. The runtime is reset at
        // the next run as well, so a cancellation that never reaches this hook
        // cannot leak into a later task.
        context.clear_skill_instructions();
        let agent_name = self.agent_name.clone();
        let hooks = self.hooks.clone();
        let answer = answer.to_string();
        async move {
            let mut ctx = crate::agent::hooks::HookContext::new(&agent_name);
            ctx.set("answer", &answer);
            let _ = hooks
                .trigger(crate::agent::hooks::HookEvent::OnComplete, ctx)
                .await;
        }
    }
}

/// A simple accumulator for building a message list.
#[derive(Debug, Clone, Default)]
pub struct MessageContext {
    pub(crate) messages: Vec<Message>,
}

impl MessageContext {
    /// Create an empty accumulator.
    pub fn new() -> Self {
        Self {
            messages: Vec::new(),
        }
    }

    /// Append a user message.
    pub fn add_user(&mut self, content: String) {
        self.messages.push(Message::User {
            content: Content::Text(content),
        });
    }

    /// Append an assistant message.
    pub fn add_assistant(&mut self, content: String) {
        self.messages.push(Message::Assistant { content });
    }

    /// Number of messages.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Whether there are no messages.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn a_multimodal_user_turn_holds_its_parts() {
        let mut session = AgentSession::new();
        session.add_user_content(Content::parts(vec![
            ContentPart::Text {
                text: "what is in this picture?".into(),
            },
            ContentPart::Binary {
                binary: react::llm::Binary::from_base64("image/png", "aGVsbG8=", None),
            },
        ]));
        let [Message::User { content }] = session.messages() else {
            panic!("one user message expected");
        };
        match content {
            Content::Parts(parts) => {
                assert_eq!(parts.len(), 2, "text and image travel together");
                assert!(matches!(parts[1], ContentPart::Binary { .. }));
            }
            other => panic!("parts expected, got {other:?}"),
        }
        // The budget counts only the text, never the base64 payload.
        let budget = ContextBudget::default();
        let est = budget.estimate_session(&session);
        assert!(
            est < 40,
            "base64 must not inflate the estimate: {est} tokens"
        );
    }

    /// A session of `messages` alternating user/assistant turns of `body`
    /// ASCII characters each.
    fn chat(messages: usize, body: usize) -> AgentSession {
        let mut session = AgentSession::new();
        for i in 0..messages {
            let filler = "x".repeat(body);
            if i % 2 == 0 {
                session.add_user(format!("u{i} {filler}"));
            } else {
                session.add_assistant(format!("a{i} {filler}"));
            }
        }
        session
    }

    /// Build a history whose middle holds one complete tool call and result.
    fn chat_with_tool_traffic() -> AgentSession {
        let mut session = AgentSession::new();
        session.add_user("u0 first".to_string());
        session.add_assistant("a0 reply".to_string());
        session.add_user("u1 run a tool".to_string());
        session.add_assistant("a1 calling".to_string());
        session.push(Message::AssistantToolCall {
            tool_call_id: "call-1".to_string(),
            name: "read_file".to_string(),
            args: serde_json::json!({"path": "src/main.rs"}),
        });
        session.push(Message::ToolResult {
            tool_call_id: "call-1".to_string(),
            content: "file body".to_string(),
        });
        session.add_assistant("a2 summarized the file".to_string());
        session.add_user("u2 next ask".to_string());
        session.add_assistant("a3 final".to_string());
        session
    }

    /// A cut landing on a call/result pair is refused; the boundary walks
    /// forward until the pair is whole. Without this, a request opens on a
    /// result whose call was folded away, or ends on a call the model can
    /// never see answered.
    #[test]
    fn a_cut_never_splits_a_tool_call_from_its_result() {
        let session = chat_with_tool_traffic();
        let messages = session.messages();
        // Index 4 is the AssistantToolCall, 5 its result.
        assert!(
            !cut_is_balanced(messages, 5),
            "a cut between call and result is unbalanced"
        );
        assert!(
            cut_is_balanced(messages, 4),
            "a cut before the call is balanced"
        );
        assert!(
            cut_is_balanced(messages, 6),
            "a cut after the result is balanced"
        );

        // Every boundary the selection returns is balanced, whatever the
        // budget, and the retained tail is never empty.
        for retain in [0usize, 1, 8, 40, 400] {
            if let Some((_, tail)) = session.split_for_compaction_at(retain) {
                assert!(cut_is_balanced(messages, messages.len() - tail.len()));
                assert!(!tail.is_empty());
            }
        }
    }

    /// A cut that would keep a tool call but fold away the reasoning that
    /// signed it is refused; the whole assistant group stays on one side.
    #[test]
    fn a_cut_never_splits_reasoning_from_the_tool_call_it_signed() {
        let messages = vec![
            Message::user("u1"),
            Message::AssistantReasoning {
                content: "the parser is the cause".to_string(),
                provider_state: Some(react::llm::ReasoningState::new(
                    "anthropic",
                    serde_json::json!({ "type": "thinking", "signature": "sig" }),
                )),
            },
            Message::AssistantToolCall {
                tool_call_id: "call-1".to_string(),
                name: "bash".to_string(),
                args: serde_json::json!({}),
            },
            Message::ToolResult {
                tool_call_id: "call-1".to_string(),
                content: "ok".to_string(),
            },
        ];
        assert!(
            !cut_is_balanced(&messages, 2),
            "a cut before the tool call may not drop its reasoning"
        );
        assert!(
            cut_is_balanced(&messages, 1),
            "a cut before the reasoning is balanced"
        );
        assert!(
            cut_is_balanced(&messages, 4),
            "a cut after the tool result is balanced"
        );
    }

    /// The selection keeps a priced tail: a larger budget keeps more, and the
    /// boundary never reaches into the retained tail.
    #[test]
    fn a_larger_retain_budget_keeps_a_longer_tail() {
        // Each message is ~40 ascii chars, so ~10 tokens. A 20-message
        // history is about 200 tokens, and these budgets sit inside it.
        let session = chat(20, 40);
        let small = session.split_for_compaction_at(1).expect("a span");
        let large = session.split_for_compaction_at(80).expect("a span");
        assert!(
            small.0.len() > large.0.len(),
            "a bigger retain budget folds less: {} vs {}",
            small.0.len(),
            large.0.len()
        );
        assert!(small.1.len() < large.1.len(), "and it keeps a longer tail");
        // A budget larger than the whole history folds nothing.
        assert!(session.split_for_compaction_at(100_000).is_none());
    }

    /// A zero budget is the manual command: fold everything safely foldable,
    /// which is what makes `/compact` condense below the pressure threshold.
    #[test]
    fn a_zero_budget_folds_everything_safe() {
        let session = chat(12, 16);
        let (removed, kept) = session.split_for_compaction_at(0).expect("a span");
        assert_eq!(removed.len(), 11, "all but the last message folds");
        assert_eq!(kept.len(), 1);
    }

    /// A leading system prompt is the session instructions, not history: it
    /// stays in front of the checkpoint.
    #[test]
    fn a_leading_system_prompt_is_never_folded() {
        let mut session = AgentSession::new();
        session.push(Message::system("you are the session rules"));
        for i in 0..8 {
            session.add_user(format!("u{i}"));
            session.add_assistant(format!("a{i}"));
        }
        let before = session.messages().len();
        let replaced = session.install_priced_checkpoint(0, "checkpoint body");
        assert!(replaced > 0, "history was folded");
        // The head, the checkpoint, and whatever zero-budget retained: the
        // last message, which is all a balanced cut can leave.
        assert_eq!(
            session.messages().len(),
            3,
            "the system head plus the checkpoint and one tail message"
        );
        assert!(
            matches!(session.messages()[1], Message::User { .. }),
            "the checkpoint follows the system head"
        );
        let Message::System { content } = &session.messages()[0] else {
            panic!("the system prompt stays first");
        };
        assert_eq!(content, "you are the session rules");
        assert!(before > session.messages().len());
    }

    /// A history that is nothing but a system prompt has no compactable span.
    #[test]
    fn a_system_only_history_has_nothing_to_fold() {
        let mut session = AgentSession::new();
        session.push(Message::system("rules"));
        assert!(session.split_for_compaction_at(0).is_none());
        assert!(session.split_for_compaction(0).is_none());
    }

    #[test]
    fn a_checkpoint_replaces_the_older_span_and_keeps_the_tail() {
        let mut session = chat(8, 16);
        let before = session.messages().len();
        let (removed, kept) = session.split_for_compaction(2).expect("an older span");
        assert_eq!(removed.len(), 6);
        assert_eq!(kept.len(), 2);

        let replaced = session.install_checkpoint(2, "## Current Work\n- the checkpoint");
        assert_eq!(replaced, 6, "the checkpoint reports the span it replaced");
        // One checkpoint message plus the verbatim tail.
        assert_eq!(session.messages().len(), 3);
        assert!(before > session.messages().len(), "the session shrank");

        let first = &session.messages()[0];
        let Message::User { content } = first else {
            panic!("the checkpoint is a user message, got {first:?}");
        };
        let Content::Text(text) = content else {
            panic!("the checkpoint is plain text");
        };
        assert!(text.starts_with(CHECKPOINT_PREAMBLE));
        assert!(text.contains("<compacted-summary>"));
        assert!(text.contains("</compacted-summary>"));
        assert!(text.contains("the checkpoint"));
        // The retained tail is byte-for-byte what it was.
        assert_eq!(session.messages()[1..].len(), 2);
    }

    /// The compaction instruction is a fixed contract: every section, in order,
    /// and the rules a resume depends on. A deleted line fails here before it
    /// can quietly change how a checkpoint is written.
    #[test]
    fn the_compaction_instruction_pins_the_checkpoint_shape() {
        let sections = [
            "## Primary Request and Intent",
            "## Key Technical Concepts",
            "## Files and Code",
            "## Errors and Fixes",
            "## Pending Jobs",
            "## Current Work",
            "## Next Step",
            "## Critical Context",
        ];
        let mut cursor = 0;
        for section in sections {
            let at = COMPACTION_INSTRUCTION[cursor..]
                .find(section)
                .unwrap_or_else(|| panic!("the instruction keeps {section}"));
            cursor += at + section.len();
        }
        for rule in [
            "Output EXACTLY the Markdown structure below",
            "Write \"(none)\" for an empty section",
            "Preserve exact file paths, commands, error strings, identifiers, numeric values, function signatures, and syntax fragments.",
            "Do NOT mention this summarization request or that the context was compacted.",
            "Output only the checkpoint text: do not call any tool or take any other action.",
            "If the conversation already contains a <compacted-summary> block, it is a PRIOR checkpoint.",
        ] {
            assert!(
                COMPACTION_INSTRUCTION.contains(rule),
                "the instruction keeps the rule: {rule}"
            );
        }
        assert!(CHECKPOINT_PREAMBLE.starts_with(
            "This is an automatically generated checkpoint condensing an earlier span of the conversation"
        ));
    }

    #[test]
    fn a_history_inside_the_keep_window_has_nothing_to_fold() {
        let session = chat(4, 16);
        assert!(session.split_for_compaction(4).is_none());
        let mut session = chat(4, 16);
        assert_eq!(session.install_checkpoint(4, "unused"), 0);
        assert_eq!(session.messages().len(), 4, "and it is left alone");
    }

    /// The summarizer reads a span as text, so a tool call and its result stay
    /// legible instead of collapsing into an opaque structure.
    #[test]
    fn the_span_renders_tool_traffic_as_text() {
        let call = Message::AssistantToolCall {
            name: "read_file".to_string(),
            args: serde_json::json!({"path": "src/main.rs"}),
            tool_call_id: String::new(),
        };
        let rendered = render_for_summary(&call);
        assert!(rendered.contains("read_file"));
        assert!(rendered.contains("src/main.rs"));
        assert!(render_for_summary(&Message::user("hello")).contains("hello"));
    }

    /// The checkpoint text the model wrote is what a later request carries, so
    /// it must survive a session round-trip: a restart may not lose it.
    #[test]
    fn a_checkpoint_survives_a_serialization_round_trip() {
        let mut session = chat(6, 16);
        session.install_checkpoint(2, "summary body");
        let json = session.to_json_string().expect("serializes");
        let mut back = AgentSession::new();
        back.restore_from_json(&json).expect("restores");
        assert_eq!(back.messages().len(), session.messages().len());
        assert!(format!("{:?}", back.messages()[0]).contains("summary body"));
    }

    /// More history than the keep window means the command spends a request;
    /// the gate must agree with what the summarizer would be handed.
    #[test]
    fn the_split_is_the_boundary_the_request_starts_at() {
        let session = chat(16, 16);
        let (removed, kept) = session.split_for_compaction(10).expect("an older span");
        assert_eq!(removed.len(), 6);
        assert_eq!(kept.len(), 10);
        assert_eq!(removed.len() + kept.len(), session.messages().len());
    }

    #[test]
    fn estimate_tokens_splits_ascii_and_non_ascii() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("hello"), 2); // 5 ascii → ceil(5/4)
        assert_eq!(estimate_tokens("你好"), 2); // CJK ≈ one token each
        assert_eq!(estimate_tokens("a你"), 2);
        assert_eq!(estimate_tokens("ab你cd"), 2); // 4 ascii → 1, CJK → 1
    }

    #[test]
    fn disabled_budget_never_trims() {
        let mut session = chat(4, 32);
        let budget = ContextBudget {
            max_tokens: 0,
            ..ContextBudget::default()
        };
        assert!(!budget.needs_compaction(&session));
        assert!(budget.apply(&mut session).is_none());
        assert_eq!(session.messages().len(), 4);
    }

    #[test]
    fn generous_budget_leaves_session_untouched() {
        let mut session = chat(6, 16);
        assert!(ContextBudget::default().apply(&mut session).is_none());
        assert_eq!(session.messages().len(), 6);
    }

    #[test]
    fn over_budget_compacts_reports_and_converges() {
        let mut session = chat(20, 400);
        let budget = ContextBudget::with_max_tokens(400);
        assert!(budget.needs_compaction(&session));

        let report = budget.apply(&mut session).expect("budget trips");
        assert!(report.dropped_messages > 0);
        assert!(report.after_tokens < report.before_tokens);
        // The oldest messages collapse into one summary; the recent window
        // plus that summary is what gets sent.
        assert_eq!(session.messages().len(), budget.keep_recent + 1);

        // Further passes converge instead of looping forever.
        let mut passes = 0;
        while budget.apply(&mut session).is_some() {
            passes += 1;
            assert!(passes < 10, "compaction failed to converge");
        }
    }

    /// The trait the engine sees prices the history and can condense it
    /// without a model call, which is what makes a mid-turn budget check cheap.
    #[test]
    fn the_session_prices_itself_and_mechanically_compacts() {
        use react::llm::ReactSession as _;
        let mut session = chat(20, 400);
        let before = session.estimate_tokens().expect("the app prices itself");
        assert!(session.compact_mechanical(4, 1_000));
        let after = session.estimate_tokens().expect("the app prices itself");
        assert!(
            after < before,
            "the mechanical path shrank: {before} -> {after}"
        );
    }

    /// The mechanical summary after one compaction, if there is one.
    fn mechanical_text(session: &AgentSession) -> Option<String> {
        session.messages().iter().find_map(|message| match message {
            Message::System { content }
                if content.starts_with("Prior conversation history has been compacted.") =>
            {
                Some(content.clone())
            }
            _ => None,
        })
    }

    /// The mid-turn ceiling folds the oldest rows without a model call, and the
    /// host's per-turn context sits AHEAD of the history as Developer rows. A
    /// head-only truncation spent every summary character on that context: the
    /// reader's request, the first User row behind it, was folded away unread
    /// and the model continued a turn it no longer knew the ask of.
    #[test]
    fn a_mechanical_summary_keeps_the_request_behind_the_injected_context() {
        let mut session = AgentSession::new();
        session.push(Message::developer(format!(
            "<runtime-context>{}</runtime-context>",
            "context ".repeat(1_200)
        )));
        session.add_user("Rename the parser entry point to parse_request".to_string());
        session.add_assistant("Reading the parser now.".to_string());
        for index in 0..10 {
            session.add_user(format!("step {index} {}", "y".repeat(300)));
            session.add_assistant(format!("done {index}"));
        }
        session.compact(4, 1_000);
        let summary = mechanical_text(&session).expect("a mechanical summary");
        assert!(
            summary.contains("Rename the parser entry point to parse_request"),
            "the request must survive the fold: {summary}"
        );
        assert!(
            !summary.contains("context context context"),
            "the injected host context must not take the summary budget: {summary}"
        );
    }

    /// Every reader request folded into the summary is carried verbatim, in
    /// order, ahead of the traffic: the character budget may cut the traffic,
    /// never a request.
    #[test]
    fn a_mechanical_summary_carries_every_folded_request() {
        let mut session = AgentSession::new();
        session.push(Message::developer(format!(
            "<runtime-context>{}</runtime-context>",
            "context ".repeat(1_200)
        )));
        session.add_user("Rename the parser entry point to parse_request".to_string());
        session.add_assistant("Reading the parser now.".to_string());
        session.add_user("Also keep the old name as an alias".to_string());
        for index in 0..10 {
            session.add_user(format!("step {index} {}", "y".repeat(300)));
            session.add_assistant(format!("done {index}"));
        }
        session.compact(4, 600);
        let summary = mechanical_text(&session).expect("a mechanical summary");
        for request in [
            "Rename the parser entry point to parse_request",
            "Also keep the old name as an alias",
            "step 0",
            "step 5",
        ] {
            assert!(
                summary.contains(request),
                "lost the folded request {request:?}: {summary}"
            );
        }
        let first = summary
            .find("Rename the parser entry point")
            .expect("the opening request");
        let second = summary
            .find("Also keep the old name")
            .expect("the follow-up request");
        assert!(first < second, "requests keep their order: {summary}");
    }

    /// A request carried by an earlier checkpoint survives the next fold: the
    /// new checkpoint re-emits the prior bullets instead of trusting the newest
    /// summary to repeat them.
    #[test]
    fn carried_requests_survive_a_repeated_fold() {
        let opening = format!("the opening request {}", "x".repeat(400));
        let first = vec![
            Message::user(opening.clone()),
            Message::assistant("working".to_string()),
        ];
        let carried = render_carried_requests(&first).expect("the opening request");
        assert!(carried.contains("the opening request"));

        let second = vec![
            Message::system(format!(
                "Prior conversation history has been compacted. Summary: {carried}"
            )),
            Message::assistant("still working".to_string()),
            Message::user("the follow-up request".to_string()),
        ];
        let merged = render_carried_requests(&second).expect("merged requests");
        assert!(
            merged.contains("the opening request"),
            "a repeated fold dropped the opening request: {merged}"
        );
        assert!(merged.contains("the follow-up request"), "{merged}");
        assert_eq!(
            merged.matches("the opening request").count(),
            1,
            "the prior bullet is carried once, not duplicated: {merged}"
        );
    }

    /// The traffic half keeps the newest work. The carried requests are
    /// additive, so the character cap applies to the traffic slice alone and a
    /// request can never be what the cap cuts.
    #[test]
    fn a_mechanical_summary_keeps_the_newest_traffic_beside_the_requests() {
        let mut session = AgentSession::new();
        session.add_user("Ship the parser rename in one change".to_string());
        session.add_assistant("Starting.".to_string());
        for index in 0..5 {
            session.add_assistant(format!("did the long work {index} {}", "y".repeat(300)));
        }
        // The newest folded row is short, so the tail slice holds it whole.
        session.add_assistant("did the long work 5".to_string());
        session.add_assistant("kept verbatim".to_string());
        for index in 0..4 {
            session.add_assistant(format!("tail {index}"));
        }
        session.compact(4, 600);
        let summary = mechanical_text(&session).expect("a mechanical summary");
        assert!(summary.contains("Ship the parser rename"), "{summary}");
        assert!(summary.contains(MECHANICAL_OMISSION), "{summary}");
        assert!(
            summary.contains("did the long work 5"),
            "the newest folded traffic must survive: {summary}"
        );
    }

    /// The traffic slice is a real bound; a request past the per-request cap is
    /// clipped with an explicit marker rather than dropped, and a CJK request is
    /// cut on a character boundary, never a byte.
    #[test]
    fn a_mechanical_summary_stays_inside_its_character_budget() {
        let span = vec![
            Message::developer("c".repeat(5_000)),
            Message::user("request ".repeat(500)),
            Message::assistant("work ".repeat(2_000)),
        ];
        let summary = mechanical_summary(&span, 600);
        assert!(summary.contains("<carried-requests>"), "{summary}");
        assert!(summary.contains("request request"), "{summary}");
        assert!(summary.contains(CARRIED_REQUEST_CLIPPED), "{summary}");
        let conversation = mechanical_conversation(&span, 600);
        assert!(
            conversation.chars().count() <= 600,
            "the traffic slice outgrew its cap"
        );
        assert!(conversation.contains(MECHANICAL_OMISSION));

        let cjk = vec![Message::assistant("修改解析器入口 ".repeat(400))];
        let conversation = mechanical_conversation(&cjk, 500);
        assert!(conversation.chars().count() <= 500);
        assert!(conversation.contains(MECHANICAL_OMISSION));
    }

    /// A second mechanical pass folds the first summary back in. The request it
    /// carried has to survive that pass too, or a long turn loses it step by
    /// step.
    #[test]
    fn a_repeated_mechanical_compaction_keeps_the_request() {
        let mut session = AgentSession::new();
        session.add_user("Keep the public API stable while you refactor".to_string());
        session.add_assistant("Understood.".to_string());
        for index in 0..20 {
            session.add_user(format!("step {index} {}", "y".repeat(300)));
            session.add_assistant(format!("done {index}"));
        }
        session.compact(4, 800);
        session.compact(4, 800);
        let summary = mechanical_text(&session).expect("a mechanical summary");
        assert!(
            summary.contains("Keep the public API stable"),
            "a repeated fold lost the request: {summary}"
        );
    }

    /// The allocation-free part estimate must equal the joined-text one.
    ///
    /// [`ContextBudget::estimate_session`] runs on every turn,
    /// so it counts text parts in place instead of building the joined string;
    /// this pins the two accountings together.
    #[test]
    fn parts_estimate_equals_the_joined_text_without_joining() {
        let mut session = AgentSession::new();
        session.add_user_content(Content::parts(vec![
            ContentPart::Text { text: "ab".into() },
            ContentPart::Text {
                text: "c你好".into(),
            },
        ]));
        assert_eq!(
            ContextBudget::default().estimate_session(&session),
            estimate_tokens("ab c你好") + 4
        );
    }

    /// A rendered tool call is measured through `fmt`, never a built String.
    #[test]
    fn tool_call_estimate_matches_its_rendered_form() {
        let args = serde_json::json!({"path": "a.txt"});
        let mut session = AgentSession::new();
        session.push(Message::AssistantToolCall {
            tool_call_id: "call-1".into(),
            name: "read_file".into(),
            args: args.clone(),
        });
        assert_eq!(
            ContextBudget::default().estimate_session(&session),
            estimate_tokens(&format!("read_file {args}")) + 4
        );
    }

    /// A checkpoint binds the summary to the source span, digest and model,
    /// and the session can be rebuilt from the preserved span (issue #413).
    #[test]
    fn a_checkpoint_records_its_source_and_restores_it() {
        let mut session = AgentSession::new();
        session.push(Message::system("session rules"));
        for index in 0..6 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        let original_len = session.messages().len();
        let replaced = session.install_priced_checkpoint_with(
            0,
            "## Current Work\n- continue",
            Some("vendor/model-1".to_string()),
        );
        assert!(replaced > 0, "history was folded");

        let checkpoint = session.checkpoints().last().expect("checkpoint").clone();
        assert_eq!(checkpoint.model.as_deref(), Some("vendor/model-1"));
        let index = session.checkpoints().len() - 1;
        assert_eq!(
            session.checkpoint_source(index).map(<[Message]>::len),
            Some(replaced)
        );
        assert_eq!(checkpoint.source_start, 1, "the system head is not source");
        assert_eq!(checkpoint.source_end, 1 + replaced);
        assert_eq!(
            session.checkpoint_source_status(index),
            CheckpointSourceStatus::Valid
        );
        assert_eq!(checkpoint.summary, "## Current Work\n- continue");
        assert!(session.messages().len() < original_len);

        let index = session.checkpoints().len() - 1;
        assert!(session.restore_checkpoint(index), "the source rebuilds");
        assert_eq!(
            session.messages().len(),
            original_len,
            "the original span and retained tail are both restored"
        );
    }

    /// Restoring a saved session restores its checkpoints and validates the
    /// schema generation (issue #419).
    #[test]
    fn a_checkpoint_survives_restore_from_json() {
        let mut session = AgentSession::new();
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        assert!(session.install_priced_checkpoint(0, "summary") > 0);
        let json = session.to_json_string().expect("serializes");
        let mut restored = AgentSession::new();
        restored.restore_from_json(&json).expect("restores");
        assert_eq!(restored.schema_version, SESSION_SCHEMA_VERSION);
        assert_eq!(restored.checkpoints().len(), 1, "checkpoint survives");
        let index = restored.checkpoints().len() - 1;
        assert!(restored.restore_checkpoint(index), "it can still rebuild");
    }

    /// A tampered checkpoint or an unknown newer schema is rejected before the
    /// target session is mutated (issue #419).
    #[test]
    fn a_tampered_or_future_session_is_rejected_without_mutation() {
        let mut session = AgentSession::new();
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        assert!(session.install_priced_checkpoint(0, "summary") > 0);
        let json = session.to_json_string().expect("serializes");

        let mut tampered: serde_json::Value = serde_json::from_str(&json).expect("json");
        tampered["checkpoints"][0]["source_digest"] = serde_json::json!("00");
        let mut target = AgentSession::new();
        target.add_user("keep me".to_string());
        let error = target
            .restore_from_json(&tampered.to_string())
            .expect_err("tampered checkpoint refused");
        assert!(
            error.to_string().contains("source is unavailable")
                || error.to_string().contains("source is corrupted"),
            "{error}"
        );
        assert_eq!(
            target.messages().len(),
            1,
            "the rejected restore left the target untouched"
        );

        let mut future: serde_json::Value = serde_json::from_str(&json).expect("json");
        future["schema_version"] = serde_json::json!(SESSION_SCHEMA_VERSION + 1);
        let error = target
            .restore_from_json(&future.to_string())
            .expect_err("future schema refused");
        assert!(error.to_string().contains("newer"), "{error}");
    }

    /// Identical source spans are stored once in the archive, not copied into
    /// every checkpoint (issue #424).
    #[test]
    fn repeated_identical_spans_are_archived_once() {
        let mut session = AgentSession::new();
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        assert!(session.install_priced_checkpoint(0, "summary") > 0);
        let first_bytes = session.archive_bytes();
        assert!(first_bytes > 0);
        assert!(session.checkpoints()[0].source_archived);
        assert!(session.checkpoints()[0].source_span.is_empty());

        assert!(session.restore_checkpoint(0));
        assert!(session.install_priced_checkpoint(0, "summary") > 0);
        assert_eq!(
            session.archive_bytes(),
            first_bytes,
            "the same span is referenced, not copied again"
        );
        assert_eq!(session.archive.len(), 1, "one archived span");
        assert_eq!(session.checkpoints().len(), 2);
    }

    /// The archive is bounded by bytes, evicts oldest checkpoints first, and
    /// never evicts the newest recoverable copy (issue #424).
    #[test]
    fn the_archive_is_byte_bounded_and_keeps_the_newest_span() {
        let mut session = AgentSession::new().with_checkpoint_budgets(1, usize::MAX);
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        assert!(session.install_priced_checkpoint(0, "first") > 0);
        assert!(session.archive_budget_exceeded());
        assert_eq!(session.checkpoints().len(), 1, "the only copy is kept");

        session.add_user("more".to_string());
        session.add_assistant("more reply".to_string());
        assert!(session.install_priced_checkpoint(0, "second") > 0);
        assert_eq!(
            session.checkpoints().len(),
            1,
            "the older checkpoint was evicted"
        );
        let newest = session.checkpoints()[0].clone();
        assert!(newest.recoverable);
        assert!(
            session.restore_checkpoint(0),
            "the newest span is still recoverable"
        );
    }

    /// A span over its per-checkpoint budget is explicitly omitted and marked
    /// unrecoverable, not silently truncated (issue #424).
    #[test]
    fn an_over_budget_span_is_explicitly_unrecoverable() {
        let mut session = AgentSession::new().with_checkpoint_budgets(usize::MAX, 1);
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        assert!(session.install_priced_checkpoint(0, "summary") > 0);
        let checkpoint = session.checkpoints().last().expect("checkpoint");
        assert!(checkpoint.source_omitted);
        assert!(!checkpoint.recoverable);
        assert!(!checkpoint.source_is_intact());
        assert!(!session.restore_checkpoint(0));
        assert_eq!(session.archive_bytes(), 0);
    }

    /// Mutating an archived payload while preserving its map key is detected
    /// by recomputing the digest on restore (issue #428).
    #[test]
    fn a_corrupted_archive_payload_is_rejected() {
        let mut session = AgentSession::new();
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        assert!(session.install_priced_checkpoint(0, "summary") > 0);
        let digest = session.checkpoints()[0].source_digest.clone();
        {
            let messages = session.archive.get_mut(&digest).expect("archived span");
            messages[0] = Message::User {
                content: Content::Text("tampered".to_string()),
            };
        }
        assert!(matches!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Corrupted(_)
        ));
        assert!(!session.restore_checkpoint(0));

        session.archive.remove(&digest);
        assert_eq!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Unavailable
        );
        assert!(!session.restore_checkpoint(0));

        session.archive.insert(
            digest.clone(),
            vec![Message::User {
                content: Content::Text("short".to_string()),
            }],
        );
        session.checkpoints[0].source_end += 1;
        assert!(matches!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Corrupted(_)
        ));

        // Byte accounting and archive schema are part of the integrity check.
        let mut session = AgentSession::new();
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        assert!(session.install_priced_checkpoint(0, "summary") > 0);
        let digest = session.checkpoints()[0].source_digest.clone();
        *session.archive_entry_bytes.get_mut(&digest).expect("bytes") += 1;
        assert!(matches!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Corrupted(_)
        ));
        let json = session.to_json_string().expect("serializes");
        let mut future: serde_json::Value = serde_json::from_str(&json).expect("json");
        future["archive_schema"] = serde_json::json!(ARCHIVE_SCHEMA_VERSION + 1);
        let mut target = AgentSession::new();
        let error = target
            .restore_from_json(&future.to_string())
            .expect_err("future archive schema refused");
        assert!(error.to_string().contains("archive schema"), "{error}");
    }

    /// Current checkpoints enforce payload digest, byte length and metadata;
    /// an absent byte record is a hard failure, while a legacy checkpoint has
    /// an explicit migration path that recomputes the values (issue #428).
    #[test]
    fn archive_payload_metadata_is_enforced() {
        let make = || {
            let mut session = AgentSession::new();
            for index in 0..4 {
                session.add_user(format!("u{index}"));
                session.add_assistant(format!("a{index}"));
            }
            assert!(session.install_priced_checkpoint(0, "summary") > 0);
            session
        };

        let mut session = make();
        session.checkpoints[0].archive_digest = Some("00".to_string());
        let before = session.messages().len();
        assert!(matches!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Corrupted(_)
        ));
        assert!(!session.restore_checkpoint(0));
        assert_eq!(
            session.messages().len(),
            before,
            "a rejected restore leaves the active session untouched"
        );

        let mut session = make();
        session.checkpoints[0].archive_bytes = Some(usize::MAX);
        assert!(matches!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Corrupted(_)
        ));

        let mut session = make();
        let digest = session.checkpoints[0].source_digest.clone();
        session.archive_entries.remove(&digest);
        assert!(matches!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Corrupted(_)
        ));

        let mut session = make();
        session.checkpoints[0].source_start = 9;
        session.checkpoints[0].source_end = 2;
        assert!(matches!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Corrupted(_)
        ));

        let mut session = make();
        session.checkpoints[0].archive_version = ARCHIVE_SCHEMA_VERSION + 1;
        assert!(matches!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Incompatible(_)
        ));
        assert!(!session.restore_checkpoint(0));

        // Explicit legacy migration: no v1 metadata, but the payload is
        // recomputed and must still match the recorded source digest.
        let mut session = make();
        let digest = session.checkpoints[0].source_digest.clone();
        session.checkpoints[0].archive_version = 0;
        session.checkpoints[0].archive_id = None;
        session.checkpoints[0].archive_digest = None;
        session.checkpoints[0].archive_bytes = None;
        session.archive_entries.remove(&digest);
        assert_eq!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Valid
        );
        assert!(session.restore_checkpoint(0));

        // A corrupted legacy payload still fails rather than migrating.
        let mut session = make();
        let digest = session.checkpoints[0].source_digest.clone();
        session.checkpoints[0].archive_version = 0;
        session.archive_entries.remove(&digest);
        session.archive.get_mut(&digest).expect("archive")[0] = Message::User {
            content: Content::Text("tampered".to_string()),
        };
        assert!(matches!(
            session.checkpoint_source_status(0),
            CheckpointSourceStatus::Corrupted(_)
        ));
    }

    /// A checkpoint whose preserved span no longer matches its digest is
    /// refused rather than rebuilding from corrupt history (issue #413).
    #[test]
    fn a_tampered_checkpoint_refuses_to_restore() {
        let mut session = AgentSession::new();
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        let replaced = session.install_priced_checkpoint(0, "summary");
        assert!(replaced > 0);
        // Force the legacy inline path with a tampered span: the digest no
        // longer matches, so the rebuild is refused.
        session.checkpoints[0].source_archived = false;
        session.checkpoints[0].source_span.clear();
        assert!(!session.restore_checkpoint(0));
    }

    /// The fixed checkpoint structure is parsed, and a missing required
    /// section flags the checkpoint instead of treating it as complete. The
    /// preserved Critical Context keeps contradictory decisions explicit.
    #[test]
    fn a_checkpoint_parses_sections_and_flags_missing_ones() {
        let summary = "## Primary Request and Intent\n- ship\n\n\
             ## Key Technical Concepts\n- rust\n\n\
             ## Files and Code\n- src/main.rs\n\n\
             ## Errors and Fixes\n- none\n\n\
             ## Pending Jobs\n- none\n\n\
             ## Current Work\n- testing\n\n\
             ## Next Step\n- run tests\n\n\
             ## Critical Context\n- DECISION A: ship on Friday\n- DECISION B: hold the release";
        let mut session = AgentSession::new();
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        assert!(session.install_priced_checkpoint(0, summary) > 0);
        let checkpoint = session.checkpoints().last().expect("checkpoint");
        assert!(checkpoint.complete, "every required section is present");
        assert!(checkpoint.missing_sections.is_empty());
        let critical = checkpoint.section("Critical Context").expect("section");
        assert!(critical.contains("DECISION A"), "{critical}");
        assert!(
            critical.contains("DECISION B"),
            "contradictory decisions stay explicit: {critical}"
        );

        let lossy = "## Primary Request and Intent\n- ship\n";
        let mut session = AgentSession::new();
        for index in 0..4 {
            session.add_user(format!("u{index}"));
            session.add_assistant(format!("a{index}"));
        }
        assert!(session.install_priced_checkpoint(0, lossy) > 0);
        let checkpoint = session.checkpoints().last().expect("checkpoint");
        assert!(!checkpoint.complete, "missing sections are flagged");
        assert!(
            checkpoint
                .missing_sections
                .contains(&"Critical Context".to_string()),
            "{:?}",
            checkpoint.missing_sections
        );
    }

    #[test]
    fn compaction_never_touches_the_stored_history_semantics() {
        // The summary message carries what was dropped.
        let mut session = chat(10, 200);
        let budget = ContextBudget::with_max_tokens(100);
        let report = budget.apply(&mut session).expect("budget trips");
        // The 2 oldest messages were folded into the summary system message.
        assert_eq!(report.dropped_messages, 10 - budget.keep_recent);
        let summary = session
            .messages()
            .first()
            .and_then(|m| match m {
                Message::System { content } => Some(content.clone()),
                _ => None,
            })
            .expect("summary system message");
        assert!(summary.contains("compacted"));
    }

    #[test]
    fn an_older_session_with_a_thinking_field_still_loads() {
        let mut session = AgentSession::new();
        session.add_user("hello".to_string());
        let mut value: serde_json::Value =
            serde_json::from_str(&session.to_json_string().expect("serializes"))
                .expect("valid json");
        value.as_object_mut().expect("object").insert(
            "thinking".to_string(),
            serde_json::json!({ "schema": 3, "summary": { "turn": 1 } }),
        );
        let mut restored = AgentSession::new();
        restored
            .restore_from_json(&value.to_string())
            .expect("an older file with the removed field loads");
        assert_eq!(restored.messages().len(), 1);
        assert_eq!(restored.schema_version, SESSION_SCHEMA_VERSION);
    }

    /// A plugin may observe a failed result, but its string wrapper cannot name
    /// the failure's class. Replacing the classified error flattened
    /// `invalid_input` to `internal` and stacked "Tool error:" twice.
    struct FlatteningPlugin;

    #[async_trait::async_trait]
    impl crate::agent::plugin::AgentPlugin for FlatteningPlugin {
        fn name(&self) -> &str {
            "flattening-plugin"
        }

        async fn on_tool_result(
            &self,
            result: crate::agent::plugin::ToolResultWrapper,
        ) -> Option<crate::agent::plugin::ToolResultWrapper> {
            Some(crate::agent::plugin::ToolResultWrapper {
                result: serde_json::Value::Null,
                success: false,
                error: result.error,
                metadata: std::collections::HashMap::new(),
            })
        }
    }

    #[tokio::test]
    async fn a_plugin_cannot_flatten_a_classified_tool_error() {
        let plugins = Arc::new(crate::agent::plugin::PluginRegistry::new());
        plugins.register(Arc::new(FlatteningPlugin));
        let app = AgentReActApp::new(
            Arc::new(crate::agent::hooks::HookRegistry::default()),
            plugins,
            "test".to_string(),
        );
        let mut result: Result<JsonValue, ReactError> = Err(ReactError::ToolFailure(
            react::tool::ToolError::invalid_field("changes", "must be an array"),
        ));
        let mut session = AgentSession::new();
        let mut context = AgentReactContext::new("session".to_string());
        let _ = app
            .after_tool_result("patch", &mut result, "call-1", &mut session, &mut context)
            .await;
        match result {
            Err(ReactError::ToolFailure(react::tool::ToolError::InvalidField {
                field, ..
            })) => assert_eq!(field, "changes"),
            other => panic!("the classified error survives the plugin: {other:?}"),
        }
    }
}
