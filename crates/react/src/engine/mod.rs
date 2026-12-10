//! The ReAct engine: an LLM loop with tools, skills, streaming, and telemetry.

use crate::llm::types::{HostGuidance, ReactContext, ReactSession, load_skill_tool};
use crate::llm::vendor::responses::{ResponsesContentPart, ResponsesItem};
use crate::llm::{
    ActionIntent, LlmClient, LlmError, LlmMessage, LlmRequest, LlmResponse, ReasoningState,
    StreamToken,
};
use crate::resilience::{ReActResilience, ResilienceError};
use crate::runtime::{HookDecision, ReActApp};
use crate::telemetry::{Telemetry, TelemetryEvent, TokenBudgetReport, TokenCounter, TokenUsage};
use crate::tool::registry::{FnTool, ToolVariant};
use crate::tool::result::ToolResult;
use crate::tool::{Tool, ToolRegistry};
use async_stream::stream;
use bus::Bus;
use dashmap::DashMap;
use futures::{Stream, StreamExt};

/// How many calls of one batch run at once.
///
/// An unbounded join_all let a fifty-call response spawn fifty shells at
/// once; a bounded window overlaps the waits that dominate a batch without
/// stampeding the machine or the provider's rate limits. Results keep the
/// model's order (`buffered`, not `buffer_unordered`).
pub const TOOL_BATCH_CONCURRENCY: usize = 8;
use log::info;
use serde_json::Value;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use thiserror::Error;
use tokio::time::{Duration, timeout};
use uuid::Uuid;

mod builder;
mod error;
mod llm_calls;
mod schema_budget;
mod skill_cache;
mod tool_calls;
mod tool_run;

pub use error::{BuilderError, ReactError};
pub use schema_budget::{
    DEFAULT_PER_TOOL_BUDGET, DEFAULT_SCHEMA_BUDGET, SchemaAccount, SchemaBudget, SchemaRejection,
    SchemaRevision,
};
pub use skill_cache::{CachedSkill, SkillCache};
pub use tool_run::{ToolCallEvent, ToolRunManager};

/// What the model is told when a turn reaches its step guard.
///
/// The guard exists so a runaway tool loop cannot spend the machine's time
/// forever. It must never end a turn mid-thought: the turn that reaches it gets
/// one closing request carrying this note, so the reader always receives what
/// the run established and what is left, instead of a `Done` with no answer.
pub const STEP_GUARD_NOTE: &str = "You have reached this turn's step budget, so no further tool calls will run. Reply in plain text now: what you established, what is still incomplete, and the next concrete step. Do not call any tools.";

/// What the model is told when a step came back empty.
///
/// A reasoning model can spend a whole step thinking and emit neither text nor
/// a tool call; without this the turn would close on a blank answer and the
/// reader would receive nothing. The retry is bounded to one per turn, and it
/// asks for the two things a harness can act on: a tool call, or an answer.
pub const EMPTY_ANSWER_NOTE: &str = "Your last reply contained no text and no tool call. Do not think further: call a tool now, or answer the reader in plain text.";

/// What the model is told when the output cap cut its reply short.
///
/// A provider caps the reply at the request's `max_tokens`; a reasoning model
/// spends that budget thinking and returns `finish_reason: "length"` with little
/// or no answer. Treating that as the answer is what turned one measured turn
/// into fifteen minutes and one sentence, so the turn continues instead: the
/// partial work is already in the session, and this note asks for the next part
/// without repeating it.
pub const TRUNCATED_NOTE: &str = "Your last reply was cut off by the output limit. Continue from exactly where you stopped: do not repeat what you already wrote, do not re-plan, and if you were still thinking, act now - call a tool or answer the reader in plain text.";

/// How many continuations one turn may spend on a cut-off reply.
///
/// A model that only ever thinks would otherwise reach the cap forever; two
/// continuations is enough for an answer split across the limit and keeps the
/// turn bounded.
const TRUNCATION_LIMIT: usize = 2;

/// Whether a reply stopped at the output cap rather than finishing.
///
/// The streaming path never sees `finish_reason`, so it compares the reported
/// completion count with the cap the request asked for: a provider that enforced
/// the cap reports exactly that count. A provider that reports no usage leaves
/// this false, which keeps the pre-existing behaviour instead of guessing.
fn cut_short(max_tokens: Option<u32>, completion_tokens: Option<u32>) -> bool {
    match (max_tokens, completion_tokens) {
        (Some(cap), Some(used)) if cap > 0 => used >= cap,
        _ => false,
    }
}

/// What the model is told when it answers an ACTION turn with prose only.
///
/// A concrete coding request has one deliverable: the work. A reply that
/// describes what should be done instead of doing it is not a smaller answer,
/// it is a different one, and the reader has to ask again. The engine spends
/// one directed retry to turn that reply into a first tool call; the note names
/// what a first step looks like and keeps the honest escape for a genuine
/// blocker.
pub const ACTION_FIRST_NOTE: &str = "This is an ACTION turn. Your first output must be a tool call, not analysis, a plan, a promise or a question. Inspect the relevant code, run the failing command, or make the edit now; then refine from the tool result.";

/// What the model is told when an ACTION turn closes without a tool call.
pub const ACTION_NOTE: &str = "This request asks for work in the workspace, and no tool has run this turn. Do not answer with instructions, a plan or a promise. Call the tools now - inspect the relevant files, run the failing command, make the change - then report what you did and what you verified. If you genuinely cannot act, say what blocks you; never claim work you did not do.";

/// What the model is told when every tool call of an ACTION turn failed.
///
/// The retry can force an attempt; it cannot make the environment succeed. What
/// it can do is refuse a completion claim built on no successful evidence: the
/// model is asked for the exact failure instead of a report of work it did not
/// finish.
pub const ACTION_FAILED_NOTE: &str = "Every tool call this turn failed, so nothing was done or verified. Do not report the work as complete. Report the exact failure, what you tried and what must change in the environment; fix the cause and retry only if you can.";

/// What the model is told when the same tool failure repeats three times.
///
/// A harness cannot fix an environment that keeps refusing the same call, and
/// letting the model retry it burns a full LLM round per attempt. The third
/// identical failure closes the tool loop and asks for a report instead.
pub const REPEAT_FAILURE_NOTE: &str = "The same tool failure has repeated three times. Stop retrying it. Report the exact error, what you tried, and what must change in the environment; do not call that tool again this turn.";

/// The number of identical failures that closes the tool loop.
const REPEAT_FAILURE_LIMIT: usize = 3;

/// Counts identical failed tool results so a retry loop cannot run forever.
#[derive(Default)]
struct RepeatedFailure {
    seen: std::collections::HashMap<String, usize>,
}

impl RepeatedFailure {
    /// Record one result; true exactly when it crosses the limit.
    fn note(&mut self, tool: &str, args: &Value, result: &str) -> bool {
        let Some(signature) = failure_signature(tool, args, result) else {
            return false;
        };
        let count = self.seen.entry(signature).or_insert(0);
        *count += 1;
        *count == REPEAT_FAILURE_LIMIT
    }
}

/// The most text one tool result may add to the model context.
///
/// The engine default for [`Self::tool_result_cap`]; a host may pass its own.
///
/// A tool that prints a megabyte (a build log, a base64 dump) must not become
/// the next request. The head and tail are kept because the failure and the
/// summary usually sit at opposite ends; the middle is the part a model can
/// ask for again with a narrower call.
const TOOL_RESULT_CAP: usize = crate::tool::result::DEFAULT_RESULT_CAP;

/// Host hook that preserves a tool result the model cap cut.
///
/// The engine passes the FULL, uncapped envelope; the host writes it somewhere
/// the model can read later and returns the path. Returning `None` leaves the
/// capped envelope unchanged.
pub trait ToolSpill: Send + Sync {
    /// Persist one full tool result and return a model-readable path.
    fn spill(&self, tool: &str, full: &str) -> Option<String>;
}

/// Host hook that keeps the full result the model was not sent.
///
/// The model reads a projection (see [`crate::tool::registry::Tool::model_view`]);
/// audit and the UI read the whole envelope. The engine passes the uncapped
/// envelope under the provider's call id, so a host can store it once and stop
/// reconstructing payload facts by parsing model text.
pub trait ToolResultSink: Send + Sync {
    /// Keep the full envelope for one call.
    fn record(&self, tool: &str, call_id: &str, full: &str);
}

/// Render one tool result as the shared envelope, capped for the model.
///
/// Every result the engine hands the model goes through here: a success keeps
/// its payload under `data`, a failure becomes a classified `error`, and a
/// result the tool itself called partial or pending keeps its continuation.
/// The envelope is what makes the next iteration's verdict independent of
/// whether a message happens to contain the words "Error:".
fn render_tool_result(
    tool: &str,
    result: &Result<Value, ReactError>,
    projected: Option<Value>,
    cap: usize,
    spill: Option<&dyn ToolSpill>,
    sink: Option<&dyn ToolResultSink>,
    call_id: &str,
) -> String {
    let envelope = match result {
        Ok(value) => ToolResult::from_value(tool, value.clone()),
        Err(error) => ToolResult::from_error(tool, &error.as_tool_error()),
    };
    // A host that keeps the full result gets it here, before any projection or
    // cap: the model reads a view, audit and the UI read the whole envelope.
    let full = sink.map(|sink| {
        let full = envelope.to_text(usize::MAX);
        sink.record(tool, call_id, &full);
        full
    });
    let (text, cut) = envelope.to_model_text_cut(projected, cap);
    if !cut {
        return text;
    }
    let full = full.unwrap_or_else(|| envelope.to_text(usize::MAX));
    let Some(path) = spill.and_then(|hook| hook.spill(tool, &full)) else {
        return text;
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(mut object)) => {
            object.insert("spill".to_string(), Value::String(path));
            Value::Object(object).to_string()
        }
        _ => text,
    }
}

/// A normalized signature for a failed tool result, or none for a success.
///
/// The verdict comes from the result envelope, so a payload that merely
/// mentions a failure is not mistaken for one and a failure whose message
/// contains no digits is still recognized.
///
/// The call's arguments are hashed into the prefix: two different commands that
/// fail with the same generic message are not one repeated failure. Digits are
/// dropped from the message (they carry PIDs, timings and line numbers, which
/// differ between two attempts at the same broken command) and the rest is
/// lowercased and collapsed to one line. The prefix is bounded so two megabyte
/// failures still compare cheaply.
fn failure_signature(tool: &str, args: &Value, result: &str) -> Option<String> {
    if !ToolResult::text_is_error(result) {
        return None;
    }
    let mut signature = String::with_capacity(96);
    signature.push_str(tool);
    signature.push(':');
    signature.push_str(&call_fingerprint(args));
    signature.push(':');
    // Two different commands that both fail with the same generic envelope are
    // not one repeated failure; the call's own arguments are part of its
    // identity. Without them, three no-match greps closed the tool loop.
    let prefix = signature.len();
    let limit = prefix + 160;
    for ch in result.chars() {
        if ch.is_ascii_digit() {
            continue;
        }
        if ch.is_alphanumeric() {
            signature.push(ch.to_ascii_lowercase());
        } else if signature.len() > prefix && !signature.ends_with(' ') {
            signature.push(' ');
        }
        if signature.len() >= limit {
            break;
        }
    }
    Some(signature)
}

/// A stable fingerprint of one call's arguments.
///
/// The repeat guard counts a failure by the tool, the arguments it ran with and
/// the normalized error, so only an unchanged retry accumulates strikes.
fn call_fingerprint(args: &Value) -> String {
    use std::hash::{Hash, Hasher};
    let encoded = serde_json::to_string(args).unwrap_or_default();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    encoded.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The prompt overhead a mid-turn budget must leave room for.
///
/// The session history is only one bucket of a request: the persona and the
/// tool schemas ride outside it. Six thousand tokens covers the shipped BSH
/// system prompt and its core tool array, so a history at this ceiling still
/// fits the provider window.
const MID_TURN_FIXED_RESERVE: usize = 6_000;
/// The newest messages a mid-turn compaction keeps verbatim.
const MID_TURN_KEEP_RECENT: usize = 8;
/// The longest mechanical summary a mid-turn compaction writes.
const MID_TURN_SUMMARY_CHARS: usize = 4_000;

/// The history ceiling for mid-turn compaction, or none when the budget is off
/// or too small to leave a usable history window.
///
/// This is the one definition of "this request is over its send-side ceiling":
/// the engine's mid-turn check and the agent's tool-schema ageing both ask it,
/// so a definition the request sheds and a history it condenses are shed for
/// the same reason at the same moment (issue #465).
pub fn mid_turn_ceiling(budget: usize) -> Option<usize> {
    (budget > MID_TURN_FIXED_RESERVE).then(|| budget - MID_TURN_FIXED_RESERVE)
}

/// The ReAct loop: LLM calls, tool execution, skills, telemetry, and resilience.
pub struct ReActEngine<A: ReActApp> {
    llm: Box<dyn LlmClient<A::Session, A::Context> + Send + Sync>,
    tools: Arc<ToolRegistry>,
    /// Send-side ceiling for one request; 0 disables mid-turn compaction.
    context_budget: usize,
    /// The most text one tool result may add to the model context. 0 keeps the
    /// engine default; a host with a workspace-level tool-output setting passes
    /// that limit so the session the model reads obeys the cap its UI does.
    tool_result_cap: usize,
    /// Per-tool overrides of [`Self::tool_result_cap`], by registered name.
    ///
    /// A tool that pages its own payload is bounded already; the generic cap
    /// must not cut that page AGAIN, because the page's continuation would then
    /// skip the text the second cut removed.
    tool_result_caps: std::collections::HashMap<String, usize>,
    /// Optional host hook for preserving results the cap cut.
    tool_spill: Option<Arc<dyn ToolSpill>>,
    /// Optional host hook that keeps the full envelope of every result.
    tool_result_sink: Option<Arc<dyn ToolResultSink>>,
    /// The step guard, when the caller asks for one. `None` is the harness
    /// contract: a turn ends when the MODEL stops asking for tools, and a
    /// healthy run must not be cut off by a number. The bound exists for
    /// embedders that need a runaway guard, not as the exit rule.
    max_steps: Option<usize>,
    parallel_tool_calls: bool,
    telemetry: Telemetry,
    llm_timeout_secs: u64,
    /// Retries after the first attempt when a provider failure is transient.
    ///
    /// A configured resilience layer's own budget takes precedence; this is
    /// the budget a host gets when it set none.
    max_retries: u32,
    model: String,
    token_counter: TokenCounter,
    react_app: A,
    resilience: Option<ReActResilience>,
    /// Cumulative tool-schema budget for the CURRENT turn. Reset at the start
    /// of every run; discovery accounts each definition before it is added.
    schema_budget: SchemaBudget,
    tool_call_count: AtomicU64,
    /// Sequence id for the current run, correlating discovery, selection and
    /// outcome events for one turn.
    turn: AtomicU64,
    tool_time_nanos: AtomicU64,
    stop_flag: Arc<AtomicBool>,
    run_manager: Arc<ToolRunManager>,
}

/// Builder for [`ReActEngine`].
pub struct ReActEngineBuilder<A: ReActApp> {
    llm: Option<Box<dyn LlmClient<A::Session, A::Context>>>,
    tools: ToolRegistry,
    max_steps: Option<usize>,
    context_budget: usize,
    tool_result_cap: usize,
    tool_result_caps: std::collections::HashMap<String, usize>,
    tool_spill: Option<Arc<dyn ToolSpill>>,
    tool_result_sink: Option<Arc<dyn ToolResultSink>>,
    parallel_tool_calls: bool,
    telemetry: Telemetry,
    resilience: Option<ReActResilience>,
    llm_timeout_secs: u64,
    max_retries: u32,
    model: String,
    token_counter: TokenCounter,
    schema_budget: SchemaBudget,
    react_app: Option<A>,
    bus: Option<Bus>,
    agent_name: String,
    _phantom: std::marker::PhantomData<A>,
}
/// Price every tool definition the request already carries.
///
/// The host admits the initial array under the same per-turn limit
/// ([`crate::tool::admission`]); pricing it here is what makes the two halves
/// one budget. A definition that overdraws the limit saturates the spend, so
/// every later reveal is refused with the ordinary report instead of pretending
/// there is room.
fn price_initial_tools<C: ReactContext>(budget: &mut SchemaBudget, context: &C) {
    for tool in context.tools().unwrap_or_default() {
        budget.account_initial(&tool.name, tool.schema_bytes());
    }
}

/// Take the definitions the model asked for and never called out of the
/// request before the next step (issue #465).
///
/// The turn-based ageing rule counts idle USER TURNS from a call, so a
/// definition discovery added and then ignored can never age there: it has
/// no call. Here the reveal is the record instead, and the schema leaves
/// the array once it has sat uncalled for
/// [`crate::tool::admission::AGED_DISCOVERY_IDLE`].
///
/// What this deliberately does NOT touch is the array the host admitted: an
/// advertised tool - `read_file`, `bash`, whatever the turn was given - has
/// no reveal on the record and stays, because the model was handed it
/// without asking and may reach for it at any point.
///
/// Nothing is lost by dropping it: the tool stays registered and callable,
/// the search still reports it, and a later `find_tool` puts the definition
/// back - priced again, which is the point, since the bytes went back to the
/// budget when it left.
fn age_discovered_tools<C: ReactContext>(
    budget: &mut SchemaBudget,
    context: &mut C,
    now: Instant,
) -> Vec<String> {
    let aged = budget.expire_aged(now, crate::tool::admission::AGED_DISCOVERY_IDLE);
    if aged.is_empty() {
        return aged;
    }
    for name in &aged {
        context.remove_tool(name);
    }
    log::debug!(
        "aged {} discovered definition(s) the model did not call: {aged:?}",
        aged.len()
    );
    aged
}

/// Report what one request is made of, before it is dispatched.
///
/// A provider bills and caches the whole request, so a total alone cannot say
/// whether the prompt, the tool array or the history is the cost. Counts only:
/// no message text, tool argument or credential leaves this function.
fn emit_request_composition<S: ReactSession, C: ReactContext>(
    telemetry: &Telemetry,
    budget: &SchemaBudget,
    turn: u64,
    persona: Option<&str>,
    request: &LlmRequest,
    session: &S,
    context: &C,
) {
    let composition = crate::telemetry::RequestComposition::measure_with_guidance(
        persona,
        context.tools().unwrap_or_default(),
        context.skills(),
        session.history(),
        &request.input,
        &request.host_guidance,
    );
    telemetry.emit(&TelemetryEvent::RequestComposition {
        turn,
        composition,
        schema_spent_bytes: budget.spent(),
        schema_limit_bytes: budget.limit(),
    });
}

/// Whether a reply should be sent back to work.
///
/// One signal: a classified ACTION turn answered with prose and no tool call.
/// An UNCLASSIFIED turn is ordinary conversation or a question the classifier
/// could not route, and an EXPLANATION turn's prose is the deliverable, so
/// neither is nudged. Guessing that an unrouted turn wanted work is what let a
/// greeting inherit a workspace directive (issue #434).
///
/// The escapes are deliberate: a turn with no acting tools cannot act, a turn
/// that already attempted a tool is handled by the failure path instead, and a
/// reply that ends in a question is the contract's own "ask once when the
/// request is too vague" arm.
fn action_nudge_due<C: ReactContext>(
    intent: ActionIntent,
    context: &C,
    closing: bool,
    trace: &TurnTrace,
    text: &str,
) -> bool {
    if closing || trace.action_nudged || trace.tool_calls > 0 || !can_act(context) {
        return false;
    }
    if text.trim().is_empty() {
        return false;
    }
    if text.trim_end().ends_with('?') || text.trim_end().ends_with('？') {
        return false;
    }
    intent == ActionIntent::Action
}

/// Whether the request carries a tool that can act on the workspace.
fn can_act<C: ReactContext>(context: &C) -> bool {
    context.tools().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| tool.name != "load_skill" && tool.name != "find_skill")
    })
}

/// The action facts one turn accumulates for its closing telemetry event.
struct TurnTrace {
    intent: ActionIntent,
    tools_available: usize,
    tool_calls: usize,
    successful_tool_calls: usize,
    tool_failures: usize,
    first_tool_step: Option<usize>,
    action_nudged: bool,
    action_failed_nudged: bool,
}

impl TurnTrace {
    fn new<C: ReactContext>(intent: ActionIntent, context: &C) -> Self {
        Self {
            intent,
            tools_available: context.tools().map_or(0, |tools| tools.len()),
            tool_calls: 0,
            successful_tool_calls: 0,
            tool_failures: 0,
            first_tool_step: None,
            action_nudged: false,
            action_failed_nudged: false,
        }
    }

    /// Record one executed tool call at its 1-based step.
    fn note_tool_call(&mut self, step: usize) {
        self.tool_calls = self.tool_calls.saturating_add(1);
        if self.first_tool_step.is_none() {
            self.first_tool_step = Some(step);
        }
    }

    /// Record whether one executed tool call succeeded.
    fn note_tool_result(&mut self, ok: bool) {
        if ok {
            self.successful_tool_calls = self.successful_tool_calls.saturating_add(1);
        } else {
            self.tool_failures = self.tool_failures.saturating_add(1);
        }
    }
}

/// Whether an ACTION turn attempted work and every attempt failed.
fn failed_action_nudge_due(intent: ActionIntent, closing: bool, trace: &TurnTrace) -> bool {
    intent == ActionIntent::Action
        && !closing
        && !trace.action_failed_nudged
        && trace.tool_calls > 0
        && trace.successful_tool_calls == 0
}

/// Pick the one corrective note a reply earns, and mark it spent.
///
/// The order is the diagnosis order: a reply with no attempt gets "act", and
/// only an attempt whose every call failed gets "report the failure instead of
/// claiming success". Each note is host guidance for the next request, not a
/// conversation message (issue #434).
fn action_retry_note<C: ReactContext>(
    intent: ActionIntent,
    context: &C,
    closing: bool,
    trace: &mut TurnTrace,
    text: &str,
) -> Option<HostGuidance> {
    if action_nudge_due(intent, context, closing, trace, text) {
        trace.action_nudged = true;
        return Some(HostGuidance::new("action-retry", ACTION_NOTE));
    }
    if failed_action_nudge_due(intent, closing, trace) {
        trace.action_failed_nudged = true;
        return Some(HostGuidance::new("action-failed", ACTION_FAILED_NOTE));
    }
    None
}

/// Report how a turn closed: did an action turn act, and did an explanation
/// turn avoid paying for tools it did not need.
fn emit_turn_outcome(
    telemetry: &Telemetry,
    turn: u64,
    trace: &TurnTrace,
    steps: usize,
    answer: &str,
) {
    if trace.intent == ActionIntent::Action
        && trace.successful_tool_calls == 0
        && !answer.is_empty()
    {
        log::warn!(
            "action turn closed without a successful tool call: turn={turn} tool_calls={} failures={} nudged={} answered={}",
            trace.tool_calls,
            trace.tool_failures,
            trace.action_nudged,
            answer.len()
        );
    }
    telemetry.emit(&TelemetryEvent::TurnOutcome {
        turn,
        intent: trace.intent,
        tools_available: trace.tools_available,
        tool_calls: trace.tool_calls,
        successful_tool_calls: trace.successful_tool_calls,
        tool_failures: trace.tool_failures,
        first_tool_step: trace.first_tool_step,
        steps,
        action_nudged: trace.action_nudged,
        action_failed_nudged: trace.action_failed_nudged,
        answer_bytes: answer.len(),
    });
}

/// What one discovery did to the live tool array.
struct SchemaReveal {
    /// The model-facing note when anything was refused.
    note: Option<String>,
    /// Definitions the result offered.
    candidates: usize,
    /// Definitions added to the next request.
    revealed: usize,
    /// Definitions refused by the budget.
    rejected: usize,
}

impl<A: ReActApp> ReActEngine<A> {
    /// The result cap one tool's envelope is rendered under.
    ///
    /// A host names a tool whose own paging already bounds it; every other tool
    /// keeps the turn's generic cap.
    fn result_cap_for(&self, tool: &str) -> usize {
        self.tool_result_caps
            .get(tool)
            .copied()
            .unwrap_or(self.tool_result_cap)
    }

    /// The projection of one result the model may read.
    ///
    /// A failure has no payload to project; a success goes through the tool's
    /// declared \`model_view\`, which defaults to the payload itself.
    fn model_payload(&self, tool: &str, result: &Result<Value, ReactError>) -> Option<Value> {
        result
            .as_ref()
            .ok()
            .map(|value| self.tools.model_view(tool, value))
    }

    /// Start configuring an engine.
    pub fn builder() -> ReActEngineBuilder<A> {
        ReActEngineBuilder::new()
    }

    /// Register a synchronous tool at runtime.
    pub fn register_tool(&self, t: Box<dyn Tool>) {
        self.tools.register_sync(t);
    }

    /// Inject `__call_id__` into the input JSON so the tool can observe its
    /// own call_id. The call_id is the engine's id for this invocation; tools
    /// use it together with the abort mechanism exposed by the binding layer
    /// (AbortSignal for JS, a Python-side signal object for nbos).
    fn inject_call_id(&self, input: &mut Value, call_id: &str) {
        if let Value::Object(map) = input {
            map.insert(
                "__call_id__".to_string(),
                Value::String(call_id.to_string()),
            );
        } else {
            // Non-object inputs (string/number) are still allowed by some
            // tools. Re-wrap as an object so we can attach the call_id.
            let original = std::mem::replace(input, Value::Null);
            *input = serde_json::json!({
                "__call_id__": call_id,
                "input": original,
            });
        }
    }

    /// Strip the engine-injected `__call_id__` from args before they are
    /// recorded in the session. The session is sent back to the LLM as
    /// context; if the injected call_id leaked into it, the LLM would start
    /// echoing `__call_id__` in its own tool-call arguments.
    fn strip_call_id(args: &Value) -> Value {
        let mut clean = args.clone();
        if let Some(obj) = clean.as_object_mut() {
            obj.remove("__call_id__");
        }
        clean
    }
    /// Add the tool definitions a find_tool result just returned to the
    /// live context, so the next model step can call them by name. The definitions
    /// carry the same name/description/schema the search reported; the search's
    /// names-only listing intentionally reveals nothing until a name is asked for.
    fn reveal_tools<C: ReactContext>(
        result: &Value,
        context: &mut C,
        budget: &mut SchemaBudget,
    ) -> SchemaReveal {
        let mut entries: Vec<&Value> = Vec::new();
        if let Some(tools) = result.get("tools").and_then(Value::as_array) {
            entries.extend(tools);
        }
        if result.get("name").is_some() && result.get("parameters").is_some() {
            entries.push(result);
        }
        let candidates = entries.len();
        let mut skipped: Vec<SchemaRejection> = Vec::new();
        let mut revealed = 0usize;
        for entry in entries {
            let Some(name) = entry.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(parameters) = entry.get("parameters") else {
                continue;
            };
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let schema_json = parameters.to_string();
            let definition =
                crate::llm::types::LlmTool::function(name, description, parameters.clone());
            let bytes = definition.schema_bytes();
            let revision =
                SchemaRevision::of(entry.get("version").and_then(Value::as_str), &schema_json);
            match budget.account(name, revision, bytes) {
                Ok(SchemaAccount::Added { .. }) => {
                    context.add_tool(definition);
                    revealed += 1;
                }
                Ok(SchemaAccount::AlreadyRevealed) => {}
                Err(rejection) => skipped.push(rejection),
            }
        }
        if skipped.is_empty() {
            return SchemaReveal {
                note: None,
                candidates,
                revealed,
                rejected: 0,
            };
        }
        let rejected = skipped.len();
        let mut note = format!(
            "Schema budget reached: {} definition(s) were NOT added this turn ({} of {} bytes spent).",
            skipped.len(),
            budget.spent(),
            budget.limit()
        );
        for rejection in skipped {
            match rejection {
                SchemaRejection::ToolTooLarge { name, bytes, limit } => {
                    note.push_str(&format!(
                        " {name} alone is {bytes} bytes, over the per-tool limit of {limit}."
                    ));
                }
                SchemaRejection::BudgetExhausted { name, bytes, .. } => {
                    note.push_str(&format!(
                        " {name} would add {bytes} bytes past the turn budget."
                    ));
                }
            }
        }
        note.push_str(
            " Continue with the tools already in your list, or ask for a narrower query.",
        );
        SchemaReveal {
            note: Some(note),
            candidates,
            revealed,
            rejected,
        }
    }

    /// Core ReAct step loop. Runs up to max_steps iterations of:
    /// LLM call → match response (ToolCall / Text+ParsedIntent / Done) → tool execution → continue
    /// Returns the final thought text.
    async fn react_loop(
        &mut self,
        persona: Option<String>,
        mut request: LlmRequest,
        session: &mut A::Session,
        context: &mut A::Context,
        turn: u64,
    ) -> Result<String, ReactError>
    where
        A::Session: ReactSession,
    {
        self.set_stop_flag(false);
        let mut thought = String::new();

        //build request
        // Reasoning is turn-local unless the provider says otherwise: a tool
        // loop replays it to the provider that produced it, and DeepSeek also
        // expects earlier turns' blocks back once tools are in play.
        if !self.llm.replays_reasoning_across_turns(&request.model) {
            session.clear_reasoning();
        }
        session.push(LlmMessage::user(request.input.clone()));

        // A turn ends when the MODEL stops asking for tools. The step bound is
        // a guard, not the exit rule: when it trips, the model gets one closing
        // turn, so a guarded turn still ends with an answer.
        let mut steps = 0usize;
        let mut closing = false;
        // One directed retry when a step comes back empty (see
        // EMPTY_ANSWER_NOTE); a second blank reply ends the turn.
        let mut nudged = false;
        // Continuations spent on a reply the output cap cut short (see
        // TRUNCATED_NOTE); a turn that only ever thinks stays bounded.
        let mut truncations = 0usize;
        let mut repeated = RepeatedFailure::default();
        // What the host said this turn asks for, and what the turn actually
        // did: reported when it closes and used to notice a talk-only action
        // turn before it is accepted as an answer.
        let mut trace = TurnTrace::new(request.intent, &*context);
        'turn: loop {
            if steps == 0 && request.intent == ActionIntent::Action {
                request
                    .host_guidance
                    .push(HostGuidance::new("action-first", ACTION_FIRST_NOTE));
            }
            if self.max_steps.is_some_and(|bound| steps >= bound) {
                if closing {
                    break;
                }
                closing = true;
                request
                    .host_guidance
                    .push(HostGuidance::new("step-guard", STEP_GUARD_NOTE));
            }
            steps += 1;

            if self.stop_flag.load(Ordering::SeqCst) {
                return Err(ReactError::HookAbort(
                    "Execution stopped by user".to_string(),
                ));
            }

            // ReActApp hook: before_llm_call
            match self
                .react_app
                .before_llm_call(&mut request, session, context)
                .await
            {
                HookDecision::Continue => {}
                HookDecision::Abort => {
                    return Err(ReactError::HookAbort("before_llm_call aborted".to_string()));
                }
                HookDecision::Error(msg) => return Err(ReactError::HookAbort(msg)),
            }

            // A definition discovery the model was handed and never called
            // leaves this request; the array the turn started with is untouched
            // (issue #465).
            age_discovered_tools(&mut self.schema_budget, context, Instant::now());
            self.fold_duplicate_bodies(session, persona.as_deref());
            self.ensure_context_fits(session, persona.as_deref());
            emit_request_composition(
                &self.telemetry,
                &self.schema_budget,
                turn,
                persona.as_deref(),
                &request,
                &*session,
                &*context,
            );

            let mut llm_response = match timeout(
                Duration::from_secs(self.llm_timeout_secs),
                self.call_llm(persona.clone(), request.clone(), session, context),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(ReactError::Timeout("LLM prediction timed out".to_string())),
            };
            // Guidance is scoped to the call that just ran: the next step starts
            // from the authored prompt unless it earns a note of its own (#434).
            // Guidance is scoped to the call that just ran: the next step starts
            // from the authored prompt unless it earns a note of its own (#434).
            request.host_guidance.clear();

            self.react_app
                .after_llm_response(
                    &mut llm_response,
                    request.request_id.as_deref(),
                    session,
                    context,
                )
                .await;

            match llm_response {
                LlmResponse::OpenAI(rsp) => {
                    let mut found_tool_call = false;

                    for choice in rsp.choices {
                        let message = &choice.message;

                        // Reasoning is turn-local: keep it as its own message so
                        // a tool loop can replay it to the same provider, never
                        // as assistant text. The session was cleared of earlier
                        // turns before this request, so nothing crosses a turn.
                        //
                        // A decoder that saw several signed or redacted blocks
                        // attaches them separately, each with its own state; one
                        // message per block is what keeps two signatures from
                        // sharing one text. A single-block response keeps the
                        // original reasoning_content / attached-state path.
                        if let Some(blocks) = message.attached_reasoning_blocks() {
                            for (content, provider_state) in blocks {
                                if !content.trim().is_empty() || provider_state.is_some() {
                                    session.push(LlmMessage::AssistantReasoning {
                                        content,
                                        provider_state,
                                    });
                                }
                            }
                        } else {
                            let reasoning = message.reasoning_text().unwrap_or_default();
                            let provider_state = message.attached_reasoning_state().or_else(|| {
                                message.reasoning_details().map(|details| {
                                    ReasoningState::new(
                                        "openai-chat",
                                        serde_json::json!({ "details": details }),
                                    )
                                })
                            });
                            if !reasoning.trim().is_empty() || provider_state.is_some() {
                                session.push(LlmMessage::AssistantReasoning {
                                    content: reasoning.to_string(),
                                    provider_state,
                                });
                            }
                        }

                        // The model's own words belong in the transcript even
                        // when the same message also carries tool calls: a
                        // dropped preamble is context the next step has to
                        // rebuild, and it is what the reader was told. Recorded
                        // BEFORE the calls so the session keeps the model's own
                        // order.
                        let mut recorded = false;
                        if let Some(content) = &message.content
                            && !content.trim().is_empty()
                        {
                            session.push(LlmMessage::assistant(content.clone()));
                            recorded = true;
                        }

                        // On the closing turn the model is asked for prose: a
                        // call it still emits is not run, so the guard costs an
                        // answer rather than one more truncated step.
                        if let Some(tool_calls) = message.tool_calls.as_ref().filter(|_| !closing) {
                            // Phase A: every call of this response is parsed and
                            // passes its before-hook first. The hooks take the
                            // session, so they stay in the model own order.
                            let mut batch: Vec<(String, String, serde_json::Value)> = Vec::new();
                            // The identity each call reports to hooks, telemetry
                            // and the failure guard. A proxy (see
                            // `Tool::proxy_target`) resolves to the tool it
                            // forwards to; the session keeps the advertised name.
                            let mut hook_names: std::collections::HashMap<String, String> =
                                std::collections::HashMap::new();
                            for tc in tool_calls {
                                found_tool_call = true;
                                let call_id = tc.id.clone();
                                let name = tc.function.name.clone().unwrap_or_default();
                                let args_str = tc.function.arguments.clone().unwrap_or_default();
                                let mut args: serde_json::Value = serde_json::from_str(&args_str)
                                    .unwrap_or(serde_json::json!({}));

                                self.inject_call_id(&mut args, &call_id);

                                let (hook_name, mut hook_args) = self.call_identity(&name, &args);
                                match self
                                    .react_app
                                    .before_tool_call(
                                        &hook_name,
                                        &mut hook_args,
                                        &call_id,
                                        session,
                                        context,
                                    )
                                    .await
                                {
                                    HookDecision::Continue => {}
                                    HookDecision::Abort => {
                                        return Err(ReactError::HookAbort(
                                            "before_tool_call aborted".to_string(),
                                        ));
                                    }
                                    HookDecision::Error(msg) => {
                                        return Err(ReactError::HookAbort(msg));
                                    }
                                }
                                // A hook may rewrite the arguments it was shown.
                                // For a proxy those are the inner arguments, so
                                // they go back where the dispatcher will read
                                // them; otherwise the call's own arguments stand.
                                if hook_name == name {
                                    args = hook_args;
                                } else {
                                    Self::write_proxy_args(&mut args, hook_args);
                                }

                                hook_names.insert(call_id.clone(), hook_name);
                                batch.push((name, call_id, args));
                            }
                            for _ in 0..batch.len() {
                                trace.note_tool_call(steps);
                            }

                            // The calls of one response do not depend on each
                            // other, so a batch of more than one runs concurrently
                            // when the caller asked for it (see AgentConfig). Each
                            // call keeps its own mutable args, so a tool that
                            // rewrites its input is read back the way it left it.
                            let results: Vec<Result<serde_json::Value, ReactError>> =
                                if self.parallel_tool_calls && batch.len() > 1 {
                                    let batch_started = Instant::now();
                                    let this: &Self = &*self;
                                    // A semaphore bounds the window instead of a
                                    // stream combinator: join_all keeps the
                                    // model's order and a plain async-block
                                    // future type, which nests inside hosts'
                                    // own spawns without tripping rustc's
                                    // higher-ranked lifetime limitation.
                                    let window = std::sync::Arc::new(tokio::sync::Semaphore::new(
                                        TOOL_BATCH_CONCURRENCY,
                                    ));
                                    let joined = futures::future::join_all(batch.iter_mut().map(
                                        |entry: &mut (String, String, serde_json::Value)| {
                                            let window = window.clone();
                                            let (name, call_id, args) =
                                                (&entry.0, &entry.1, &mut entry.2);
                                            async move {
                                                let _permit = window
                                                    .acquire()
                                                    .await
                                                    .expect("the batch window stays open");
                                                this.run_tool_resilient(name, args, call_id).await
                                            }
                                        },
                                    ))
                                    .await;
                                    self.tool_call_count
                                        .fetch_add(batch.len() as u64, Ordering::Relaxed);
                                    self.tool_time_nanos.fetch_add(
                                        batch_started.elapsed().as_nanos() as u64,
                                        Ordering::Relaxed,
                                    );
                                    joined
                                } else {
                                    let mut out = Vec::with_capacity(batch.len());
                                    for (name, call_id, args) in batch.iter_mut() {
                                        let tool_started = Instant::now();
                                        let result =
                                            self.run_tool_resilient(name, args, call_id).await;
                                        self.tool_call_count.fetch_add(1, Ordering::Relaxed);
                                        self.tool_time_nanos.fetch_add(
                                            tool_started.elapsed().as_nanos() as u64,
                                            Ordering::Relaxed,
                                        );
                                        out.push(result);
                                    }
                                    out
                                };

                            // Hooks and the session keep the model's order, so what
                            // the transcript records does not depend on which call
                            // finished first.
                            for ((name, call_id, args), mut result) in
                                batch.into_iter().zip(results)
                            {
                                // A discovery adds the reported schemas to the
                                // live context, so the next model step can call
                                // those tools directly by name.
                                if name == "find_tool"
                                    && let Ok(reported) = &mut result
                                {
                                    let reveal = Self::reveal_tools(
                                        reported,
                                        context,
                                        &mut self.schema_budget,
                                    );
                                    self.telemetry.emit(&TelemetryEvent::ToolDiscovery {
                                        turn,
                                        candidates: reveal.candidates,
                                        revealed: reveal.revealed,
                                        rejected: reveal.rejected,
                                        spent_bytes: self.schema_budget.spent(),
                                    });
                                    if let Some(note) = reveal.note
                                        && let Some(object) = reported.as_object_mut()
                                    {
                                        object.insert("budget".to_string(), Value::String(note));
                                    }
                                }
                                // What the call actually was, when the tool that
                                // ran was a dispatcher for another one.
                                let observed =
                                    hook_names.remove(&call_id).unwrap_or_else(|| name.clone());
                                // A discovered definition the model actually
                                // used is settled for the rest of the turn
                                // (issue #465); only an uncalled one ages.
                                if result.is_ok() {
                                    self.schema_budget.mark_called(&observed);
                                }
                                match self
                                    .react_app
                                    .after_tool_result(
                                        &observed,
                                        &mut result,
                                        &call_id,
                                        session,
                                        context,
                                    )
                                    .await
                                {
                                    HookDecision::Continue => {}
                                    HookDecision::Abort => {
                                        return Err(ReactError::HookAbort(
                                            "after_tool_call aborted".to_string(),
                                        ));
                                    }
                                    HookDecision::Error(msg) => {
                                        return Err(ReactError::HookAbort(msg));
                                    }
                                }

                                // One envelope for the whole result, capped
                                // with the same ceiling the streaming loop
                                // applies, before anything reaches the session.
                                let projected = self.model_payload(&observed, &result);
                                let result_text = render_tool_result(
                                    &observed,
                                    &result,
                                    projected,
                                    self.result_cap_for(&observed),
                                    self.tool_spill.as_deref(),
                                    self.tool_result_sink.as_deref(),
                                    &call_id,
                                );
                                trace.note_tool_result(result.is_ok());

                                if let Ok(ret) = &result {
                                    self.telemetry.emit(&TelemetryEvent::ToolInvocation {
                                        tool: observed.clone(),
                                        input: args.clone(),
                                        output: ret.clone(),
                                    });
                                    self.telemetry.emit(&TelemetryEvent::ToolSelection {
                                        turn,
                                        tool: observed.clone(),
                                        discovered: self.schema_budget.was_revealed(&observed),
                                    });

                                    session.push(LlmMessage::AssistantToolCall {
                                        tool_call_id: call_id.clone(),
                                        name: name.clone(),
                                        args: Self::strip_call_id(&args),
                                    });
                                    session.push(LlmMessage::ToolResult {
                                        tool_call_id: call_id,
                                        content: result_text.clone(),
                                    });
                                } else {
                                    session.push(LlmMessage::AssistantToolCall {
                                        tool_call_id: call_id.clone(),
                                        name: name.clone(),
                                        args: Self::strip_call_id(&args),
                                    });
                                    session.push(LlmMessage::ToolResult {
                                        tool_call_id: call_id,
                                        content: result_text.clone(),
                                    });
                                }
                                let failure_text = result_text;
                                if repeated.note(
                                    &observed,
                                    &Self::strip_call_id(&args),
                                    &failure_text,
                                ) {
                                    closing = true;
                                    request.host_guidance.push(HostGuidance::new(
                                        "repeat-failure",
                                        REPEAT_FAILURE_NOTE,
                                    ));
                                }
                            }
                        }

                        // A response with no tool call is the answer: the text
                        // recorded above IS the final thought.
                        if !found_tool_call
                            && let Some(content) = &message.content
                            && !content.is_empty()
                        {
                            thought = content.clone();
                            if let Some(pos) = thought.find("Final Answer:") {
                                thought =
                                    thought[(pos + "Final Answer:".len())..].trim().to_string();
                            }
                            self.react_app.on_thought(&thought, session, context).await;
                        }

                        // A blank step ends the turn with nothing: give the model
                        // one directed retry instead of closing on silence.
                        if !found_tool_call && thought.trim().is_empty() && !nudged {
                            nudged = true;
                            request
                                .host_guidance
                                .push(HostGuidance::new("empty-answer", EMPTY_ANSWER_NOTE));
                            continue 'turn;
                        }

                        let finish = choice.finish_reason.as_deref();
                        // A reply the output cap cut off is not an answer:
                        // continue it, bounded, instead of reporting a
                        // fragment. The partial text is already in the
                        // session, so the note asks for the next part only.
                        if finish == Some("length") && !closing && truncations < TRUNCATION_LIMIT {
                            truncations += 1;
                            request
                                .host_guidance
                                .push(HostGuidance::new("truncated", TRUNCATED_NOTE));
                            continue 'turn;
                        }
                        // An ACTION turn answered with prose only has not done
                        // the work yet: spend one directed retry before the
                        // reply is accepted as the answer.
                        if !found_tool_call
                            && let Some(note) = action_retry_note(
                                request.intent,
                                &*context,
                                closing,
                                &mut trace,
                                &thought,
                            )
                        {
                            request.host_guidance.push(note);
                            continue 'turn;
                        }
                        if finish.is_some() && finish != Some("tool_calls") {
                            if !recorded {
                                session.push(LlmMessage::assistant(thought.clone()));
                            }
                            self.react_app
                                .on_final_answer(&thought, session, context)
                                .await;
                            self.telemetry.emit(&TelemetryEvent::FinalAnswer {
                                turn,
                                answer: thought.clone(),
                            });
                            emit_turn_outcome(&self.telemetry, turn, &trace, steps, &thought);
                            return Ok(thought);
                        }
                        if !found_tool_call {
                            if !recorded {
                                session.push(LlmMessage::assistant(thought.clone()));
                            }
                            self.react_app
                                .on_final_answer(&thought, session, context)
                                .await;
                            self.telemetry.emit(&TelemetryEvent::FinalAnswer {
                                turn,
                                answer: thought.clone(),
                            });
                            emit_turn_outcome(&self.telemetry, turn, &trace, steps, &thought);
                            return Ok(thought);
                        }
                    }
                }
                LlmResponse::Responses(rsp) => {
                    let mut found_tool_call = false;
                    let mut assistant_text = String::new();

                    for item in &rsp.output {
                        match item {
                            ResponsesItem::Reasoning {
                                id,
                                encrypted_content,
                                summary,
                                content: parts,
                                signature,
                            } => {
                                let content = summary
                                    .iter()
                                    .map(|part| part.text.as_str())
                                    .chain(parts.iter().map(|part| part.text.as_str()))
                                    .filter(|text| !text.trim().is_empty())
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                if content.is_empty()
                                    && id.is_empty()
                                    && encrypted_content.is_none()
                                {
                                    continue;
                                }
                                // Keep every field the item carried: content,
                                // summary and signature are what a provider such
                                // as OpenRouter requires to be replayed
                                // unmodified inside this turn's tool loop. The
                                // part tags are rebuilt because the decoded
                                // struct keeps only the text, and DeepSeek
                                // requires `reasoning_text` parts verbatim.
                                let content_parts = parts
                                    .iter()
                                    .map(|part| {
                                        serde_json::json!({
                                            "type": "reasoning_text",
                                            "text": part.text,
                                        })
                                    })
                                    .collect::<Vec<_>>();
                                let summary_parts = summary
                                    .iter()
                                    .map(|part| {
                                        serde_json::json!({
                                            "type": "summary_text",
                                            "text": part.text,
                                        })
                                    })
                                    .collect::<Vec<_>>();
                                let state = ReasoningState::new(
                                    "openai-responses",
                                    serde_json::json!({
                                        "id": id,
                                        "encrypted_content": encrypted_content,
                                        "content": content_parts,
                                        "summary": summary_parts,
                                        "signature": signature,
                                    }),
                                );
                                session.push(LlmMessage::AssistantReasoning {
                                    content,
                                    provider_state: Some(state),
                                });
                            }
                            ResponsesItem::FunctionCall {
                                call_id,
                                name,
                                arguments,
                                ..
                            } => {
                                // Closing turn: the call is not run (see the
                                // OpenAI arm); its text becomes the answer.
                                if closing {
                                    continue;
                                }
                                found_tool_call = true;
                                let call_id = call_id.clone();
                                let name = name.clone();
                                let mut args: Value = serde_json::from_str(arguments)
                                    .unwrap_or(serde_json::json!({}));

                                self.inject_call_id(&mut args, &call_id);

                                // A dispatcher reports the tool it forwarded to;
                                // everything below keys off that identity.
                                let (observed, mut hook_args) = self.call_identity(&name, &args);
                                match self
                                    .react_app
                                    .before_tool_call(
                                        &observed,
                                        &mut hook_args,
                                        &call_id,
                                        session,
                                        context,
                                    )
                                    .await
                                {
                                    HookDecision::Continue => {}
                                    HookDecision::Abort => {
                                        return Err(ReactError::HookAbort(
                                            "before_tool_call aborted".to_string(),
                                        ));
                                    }
                                    HookDecision::Error(msg) => {
                                        return Err(ReactError::HookAbort(msg));
                                    }
                                }
                                if observed == name {
                                    args = hook_args;
                                } else {
                                    Self::write_proxy_args(&mut args, hook_args);
                                }

                                let tool_started = Instant::now();
                                let mut result =
                                    self.run_tool_resilient(&name, &mut args, &call_id).await;
                                // A discovered definition the model actually
                                // used is settled for the rest of the turn
                                // (issue #465); only an uncalled one ages.
                                if result.is_ok() {
                                    self.schema_budget.mark_called(&observed);
                                }
                                self.tool_call_count.fetch_add(1, Ordering::Relaxed);
                                self.tool_time_nanos.fetch_add(
                                    tool_started.elapsed().as_nanos() as u64,
                                    Ordering::Relaxed,
                                );

                                // A discovery reveals the reported schemas to
                                // the next request so the model can call them
                                // directly.
                                if name == "find_tool"
                                    && let Ok(reported) = &mut result
                                {
                                    let reveal = Self::reveal_tools(
                                        reported,
                                        context,
                                        &mut self.schema_budget,
                                    );
                                    self.telemetry.emit(&TelemetryEvent::ToolDiscovery {
                                        turn,
                                        candidates: reveal.candidates,
                                        revealed: reveal.revealed,
                                        rejected: reveal.rejected,
                                        spent_bytes: self.schema_budget.spent(),
                                    });
                                    if let Some(note) = reveal.note
                                        && let Some(object) = reported.as_object_mut()
                                    {
                                        object.insert("budget".to_string(), Value::String(note));
                                    }
                                }

                                match self
                                    .react_app
                                    .after_tool_result(
                                        &observed,
                                        &mut result,
                                        &call_id,
                                        session,
                                        context,
                                    )
                                    .await
                                {
                                    HookDecision::Continue => {}
                                    HookDecision::Abort => {
                                        return Err(ReactError::HookAbort(
                                            "after_tool_call aborted".to_string(),
                                        ));
                                    }
                                    HookDecision::Error(msg) => {
                                        return Err(ReactError::HookAbort(msg));
                                    }
                                }

                                // One envelope for the whole result, capped
                                // with the same ceiling the streaming loop
                                // applies, before anything reaches the session.
                                let projected = self.model_payload(&observed, &result);
                                let result_text = render_tool_result(
                                    &observed,
                                    &result,
                                    projected,
                                    self.result_cap_for(&observed),
                                    self.tool_spill.as_deref(),
                                    self.tool_result_sink.as_deref(),
                                    &call_id,
                                );
                                trace.note_tool_result(result.is_ok());

                                if let Ok(ret) = &result {
                                    self.telemetry.emit(&TelemetryEvent::ToolInvocation {
                                        tool: observed.clone(),
                                        input: args.clone(),
                                        output: ret.clone(),
                                    });
                                    self.telemetry.emit(&TelemetryEvent::ToolSelection {
                                        turn,
                                        tool: observed.clone(),
                                        discovered: self.schema_budget.was_revealed(&observed),
                                    });

                                    session.push(LlmMessage::AssistantToolCall {
                                        tool_call_id: call_id.clone(),
                                        name: name.clone(),
                                        args: Self::strip_call_id(&args),
                                    });
                                    session.push(LlmMessage::ToolResult {
                                        tool_call_id: call_id,
                                        content: result_text.clone(),
                                    });
                                } else {
                                    session.push(LlmMessage::AssistantToolCall {
                                        tool_call_id: call_id.clone(),
                                        name: name.clone(),
                                        args: Self::strip_call_id(&args),
                                    });
                                    session.push(LlmMessage::ToolResult {
                                        tool_call_id: call_id,
                                        content: result_text.clone(),
                                    });
                                }
                                let failure_text = result_text;
                                if repeated.note(
                                    &observed,
                                    &Self::strip_call_id(&args),
                                    &failure_text,
                                ) {
                                    closing = true;
                                    request.host_guidance.push(HostGuidance::new(
                                        "repeat-failure",
                                        REPEAT_FAILURE_NOTE,
                                    ));
                                }
                            }
                            ResponsesItem::Message { content, .. } => {
                                for part in content {
                                    if let ResponsesContentPart::OutputText { text, .. } = part {
                                        assistant_text.push_str(text);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    if !found_tool_call {
                        if !assistant_text.is_empty() {
                            thought = assistant_text.trim().to_string();
                            if let Some(pos) = thought.find("Final Answer:") {
                                thought =
                                    thought[(pos + "Final Answer:".len())..].trim().to_string();
                            }
                            self.react_app.on_thought(&thought, session, context).await;
                            session.push(LlmMessage::assistant(thought.clone()));
                        }
                        // The same action contract the OpenAI arm applies:
                        // one directed retry when an actionable turn came back
                        // as prose only.
                        if !found_tool_call
                            && let Some(note) = action_retry_note(
                                request.intent,
                                &*context,
                                closing,
                                &mut trace,
                                &thought,
                            )
                        {
                            request.host_guidance.push(note);
                            continue 'turn;
                        }
                        self.react_app
                            .on_final_answer(&thought, session, context)
                            .await;
                        self.telemetry.emit(&TelemetryEvent::FinalAnswer {
                            turn,
                            answer: thought.clone(),
                        });
                        emit_turn_outcome(&self.telemetry, turn, &trace, steps, &thought);
                        return Ok(thought);
                    }
                }
            }
        }

        session.push(LlmMessage::assistant(thought.clone()));
        self.react_app
            .on_final_answer(&thought, session, context)
            .await;
        self.telemetry.emit(&TelemetryEvent::FinalAnswer {
            turn,
            answer: thought.clone(),
        });
        emit_turn_outcome(&self.telemetry, turn, &trace, steps, &thought);
        Ok(thought)
    }

    /// Run the ReAct loop to completion and return the final answer.
    pub async fn react(
        &mut self,
        persona: Option<String>,
        request: LlmRequest,
        session: &mut A::Session,
        context: &mut A::Context,
    ) -> Result<String, ReactError>
    where
        A::Session: ReactSession,
    {
        if !request.model.is_empty() {
            self.model.clone_from(&request.model);
        }

        // Each turn gets a fresh cumulative schema budget.
        self.schema_budget.reset();
        let turn = self.turn.fetch_add(1, Ordering::Relaxed) + 1;
        context.add_tool(load_skill_tool());
        // The array the host assembled spends the same budget a discovery
        // does, so the two cannot add up to an unbounded request.
        price_initial_tools(&mut self.schema_budget, &*context);

        self.react_loop(persona, request, session, context, turn)
            .await
    }

    /// Run the ReAct loop, streaming tokens as they arrive.
    pub fn react_stream<'a>(
        &'a mut self,
        persona: Option<String>,
        request: LlmRequest,
        session: &'a mut A::Session,
        context: &'a mut A::Context,
    ) -> Pin<Box<dyn Stream<Item = Result<StreamToken, ReactError>> + Send + 'a>>
    where
        A::Session: ReactSession,
        A::Context: ReactContext,
    {
        self.set_stop_flag(false);
        // Each turn gets a fresh cumulative schema budget.
        self.schema_budget.reset();
        let turn = self.turn.fetch_add(1, Ordering::Relaxed) + 1;

        // Reasoning belongs to the turn that produced it: clear any prior-turn
        // block before this turn's first request, then add the reader input. A
        // provider that expects pass-back (DeepSeek with tools) keeps them.
        if !self.llm.replays_reasoning_across_turns(&request.model) {
            session.clear_reasoning();
        }
        session.push(LlmMessage::user(request.input.clone()));

        let stream = stream! {
            let mut loaded_skills: std::collections::HashMap<String, (String, String)> = std::collections::HashMap::new();
            let mut request = request;
            let mut steps = 0usize;
            // See `react_loop`: the bound guards against a runaway loop, and a
            // guarded turn closes with an answer instead of a bare `Done`.
            let mut closing = false;
            // One directed retry when a step streams nothing at all.
            let mut nudged = false;
            // Continuations spent on a reply the output cap cut short.
            let mut truncations = 0usize;
            // The same failed call three times closes the loop and asks for a
            // report instead of paying one more round.
            let mut repeated = RepeatedFailure::default();

            context.add_tool(load_skill_tool());
            price_initial_tools(&mut self.schema_budget, &*context);
            let mut trace = TurnTrace::new(request.intent, &*context);
            // Reasoning blocks of the CURRENT turn. Text accumulates until a
            // provider state closes the block (Anthropic's signature, a
            // Responses item) or the step ends; a state with no text is its own
            // block (redacted thinking). Each block becomes one
            // `AssistantReasoning` message so the provider can replay it
            // verbatim on the next step of this turn.
            let mut step_reasoning_blocks: Vec<(String, Option<ReasoningState>)> = Vec::new();
            let mut step_reasoning_text = String::new();

            loop {
                if self.stop_flag.load(Ordering::SeqCst) {
                    yield Err(ReactError::HookAbort("Execution stopped by user".to_string()));
                    break;
                }

                // The streaming loop drives the same ReAct steps as
                // `react_loop`, so it honours the same guard. The bound stops a
                // runaway loop; it does not end a turn, which is why reaching it
                // pushes one closing request instead of yielding `Done` with no
                // answer.
                if self.max_steps.is_some_and(|bound| steps >= bound) {
                    if closing {
                        yield Ok(StreamToken::Done);
                        break;
                    }
                    closing = true;
                    request
                        .host_guidance
                        .push(HostGuidance::new("step-guard", STEP_GUARD_NOTE));
                }
                steps += 1;

                match self.react_app
                    .before_llm_call(&mut request, session, context)
                    .await
                {
                    HookDecision::Continue => {}
                    HookDecision::Abort => {
                        yield Err(ReactError::HookAbort("before_llm_call aborted".to_string()));
                        break;
                    }
                    HookDecision::Error(msg) => {
                        yield Err(ReactError::HookAbort(msg));
                        break;
                    }
                }

                // A definition discovery the model was handed and never called
                // leaves this request; the array the turn started with is
                // untouched (issue #465).
                age_discovered_tools(&mut self.schema_budget, context, Instant::now());
                self.fold_duplicate_bodies(session, persona.as_deref());
                self.ensure_context_fits(session, persona.as_deref());
                emit_request_composition(
                    &self.telemetry,
                    &self.schema_budget,
                    turn,
                    persona.as_deref(),
                    &request,
                    &*session,
                    &*context,
                );

                let llm_stream = match self.call_llm_stream(persona.clone(),request.clone(), session, context).await {
                    Ok(s) => s,
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                };
                // Guidance is scoped to the call that just ran: the next step
                // starts from the authored prompt unless it earns a note of its
                // own (issue #434).
                request.host_guidance.clear();

                futures::pin_mut!(llm_stream);
                let mut full_response = String::new();
                let mut saw_tool_call = false;
                // Whether the words collected so far already reached the session.
                let mut recorded = false;
                // The completion count the provider reported for THIS step: a
                // stream carries no finish_reason, so this is what tells a
                // capped reply from a finished one.
                let mut step_completion: Option<u32> = None;

                while let Some(item) = llm_stream.next().await {
                    match item {
                        Ok(StreamToken::Text(text)) => {
                            full_response.push_str(&text);
                            yield Ok(StreamToken::Text(text));
                        }
                        Ok(StreamToken::ReasoningContent(text)) => {
                            step_reasoning_text.push_str(&text);
                            yield Ok(StreamToken::ReasoningContent(text));
                        }
                        Ok(StreamToken::ReasoningState(state)) => {
                            // The state closes the block whose text arrived
                            // before it. No text means the block is state-only
                            // (for example Anthropic redacted thinking), which
                            // still needs its own message to survive replay.
                            let content = std::mem::take(&mut step_reasoning_text);
                            step_reasoning_blocks.push((content, Some(state.clone())));
                            yield Ok(StreamToken::ReasoningState(state));
                        }
                        Ok(StreamToken::ToolResult { name, output, ms }) => {
                            // Providers never emit this; pass through for
                            // callers that replay recorded token streams.
                            yield Ok(StreamToken::ToolResult { name, output, ms });
                        }
                        Ok(StreamToken::Usage(usage)) => {
                            // The provider's cache breakdown, when it sends one: the
                            // only source for a cache-hit figure, and a provider that
                            // omits it has to read as unknown rather than as 0%.
                            let cached = usage
                                .prompt_tokens_details
                                .as_ref()
                                .and_then(|d| d.cached_tokens)
                                .unwrap_or(0);
                            let token_usage = TokenUsage::new(
                                usage.prompt_tokens,
                                usage.completion_tokens,
                            )
                            .with_cached(cached);
                            self.token_counter.update_from_response(token_usage);
                            step_completion = Some(usage.completion_tokens);
                            yield Ok(StreamToken::Usage(usage));
                        }
                        Ok(StreamToken::Done) => {
                            break;// End of LLM response stream
                        }
                        Ok(StreamToken::ToolCall { name, mut args, id }) => {
                            // The closing turn asks for prose, not work: a call
                            // here is not run, so the turn ends with an answer
                            // instead of one more step.
                            if closing {
                                continue;
                            }
                            // The reasoning that introduced this call belongs to
                            // this step; record it before the call runs so the
                            // next step can replay it.
                            Self::flush_step_reasoning(
                                session,
                                &mut step_reasoning_blocks,
                                &mut step_reasoning_text,
                            );
                            saw_tool_call = true;
                            trace.note_tool_call(steps);
                            // Keep the words that introduced the call: the
                            // transcript is the model's own context, so a dropped
                            // preamble is context it has to rebuild on the next
                            // step. Pushed before the call, in the model's order.
                            if !recorded && !full_response.trim().is_empty() {
                                session.push(LlmMessage::assistant(full_response.clone()));
                                recorded = true;
                            }
                            yield Ok(StreamToken::ToolCall { name: name.clone(), args: args.clone(), id: id.clone() });

                            let call_id = id.unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()));

                            self.inject_call_id(&mut args, &call_id);

                            // A dispatcher reports the tool it forwarded to; the
                            // hooks, telemetry and failure guard all follow that.
                            let (observed, mut hook_args) = self.call_identity(&name, &args);
                            match self.react_app
                                .before_tool_call(&observed, &mut hook_args, &call_id, session, context)
                                .await
                            {
                                HookDecision::Continue => {}
                                HookDecision::Abort => {
                                    yield Err(ReactError::HookAbort(
                                        "before_tool_call aborted".to_string(),
                                    ));
                                    break;
                                }
                                HookDecision::Error(msg) => {
                                    yield Err(ReactError::HookAbort(msg));
                                    break;
                                }
                            }
                            if observed == name {
                                args = hook_args;
                            } else {
                                Self::write_proxy_args(&mut args, hook_args);
                            }
                            let tool_started = Instant::now();
                            let mut result = if name == "load_skill" {
                                let skill_name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                if let Some((instructions, skill_dir)) = loaded_skills.get(skill_name) {
                                    Ok(serde_json::json!({
                                        "name": skill_name,
                                        "instructions": instructions,
                                        "skill_dir": skill_dir,
                                        "cached": true
                                    }))
                                } else {
                                    self.run_tool_resilient(&name, &mut args, &call_id).await
                                }
                            } else {
                                self.run_tool_resilient(&name, &mut args, &call_id).await
                            };
                            // A discovered definition the model actually used
                            // is settled for the rest of the turn (issue #465);
                            // only an uncalled one ages.
                            if result.is_ok() {
                                self.schema_budget.mark_called(&observed);
                            }
                            self.tool_call_count.fetch_add(1, Ordering::Relaxed);
                            self.tool_time_nanos
                                .fetch_add(tool_started.elapsed().as_nanos() as u64, Ordering::Relaxed);

                            // A discovery reveals the reported schemas to the
                            // next request so the model can call them directly.
                            if name == "find_tool"
                                && let Ok(reported) = &mut result {
                                    let reveal = Self::reveal_tools(
                                        reported,
                                        context,
                                        &mut self.schema_budget,
                                    );
                                    self.telemetry.emit(&TelemetryEvent::ToolDiscovery {
                                        turn,
                                        candidates: reveal.candidates,
                                        revealed: reveal.revealed,
                                        rejected: reveal.rejected,
                                        spent_bytes: self.schema_budget.spent(),
                                    });
                                    if let Some(note) = reveal.note
                                        && let Some(object) = reported.as_object_mut() {
                                            object.insert("budget".to_string(), Value::String(note));
                                        }
                                }

                            match self.react_app
                                .after_tool_result(
                                    &observed,
                                    &mut result,
                                    &call_id,
                                    session,
                                    context,
                                )
                                .await
                                {
                                HookDecision::Continue => {}
                                HookDecision::Abort => {
                                    yield Err(ReactError::HookAbort(
                                        "after_tool_call aborted".to_string(),
                                    ));
                                    break;
                                }
                                HookDecision::Error(msg) => {
                                    yield Err(ReactError::HookAbort(msg));
                                    break;
                                }
                            }

                            if let Ok(ref ret) = result {
                                if name == "load_skill" {
                                    let skill_name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                    let instructions = ret.get("instructions").and_then(|v| v.as_str()).unwrap_or("");
                                    let skill_dir = ret.get("skill_dir").and_then(|v| v.as_str()).unwrap_or("");
                                    if !instructions.is_empty() && !ret.get("cached").and_then(|v| v.as_bool()).unwrap_or(false) {
                                        loaded_skills.insert(skill_name.to_string(), (instructions.to_string(), skill_dir.to_string()));
                                    }
                                }
                                self.telemetry.emit(&TelemetryEvent::ToolInvocation {
                                    tool: observed.clone(),
                                    input: args.clone(),
                                    output: ret.clone(),
                                });
                                self.telemetry.emit(&TelemetryEvent::ToolSelection {
                                    turn,
                                    tool: observed.clone(),
                                    discovered: self.schema_budget.was_revealed(&observed),
                                });
                            }
                            // The same envelope the batch paths use, so a
                            // streamed turn and a collected one read alike.
                            let projected = self.model_payload(&observed, &result);
                            let result_text = render_tool_result(
                                &observed,
                                &result,
                                projected,
                                self.result_cap_for(&observed),
                                self.tool_spill.as_deref(),
                                self.tool_result_sink.as_deref(),
                                &call_id,
                            );
                            trace.note_tool_result(result.is_ok());

                            // A failed call is the one line the log was
                            // missing: policy refusals, broken environments and
                            // timeouts used to be visible only to the model.
                            if ToolResult::text_is_error(&result_text) {
                                let head: String = result_text.chars().take(240).collect();
                                log::warn!("tool {name} failed: {head}");
                            }

                            // Surface the finished call to stream observers
                            // (GUI timeline) with its wall-clock duration.
                            yield Ok(StreamToken::ToolResult {
                                name: name.clone(),
                                output: result_text.clone(),
                                ms: tool_started.elapsed().as_millis() as u64,
                            });

                            session.push(LlmMessage::assistant_tool_call(call_id.clone(), name.clone(), Self::strip_call_id(&args)));
                            session.push(LlmMessage::tool_result(call_id.clone(), result_text.clone()));
                            // A failing command that is retried unchanged is
                            // the environment refusing, not the model learning:
                            // three strikes and the turn closes with a report.
                            if repeated.note(&observed, &Self::strip_call_id(&args), &result_text) {
                                closing = true;
                                request
                                        .host_guidance
                                        .push(HostGuidance::new("repeat-failure", REPEAT_FAILURE_NOTE));
                            }
                        }
                        Err(e) => {
                            // The provider failed after some reasoning arrived:
                            // keep the bounded summary before handing the error
                            // to the consumer.
                            Self::flush_step_reasoning(
                                session,
                                &mut step_reasoning_blocks,
                                &mut step_reasoning_text,
                            );
                            yield Err(ReactError::Llm(e));
                            break;
                        }
                        Ok(StreamToken::Stopped) => {
                            // A stopped turn is not complete. Fold what arrived
                            // and leave the phase in progress for a resume.
                            Self::flush_step_reasoning(
                                session,
                                &mut step_reasoning_blocks,
                                &mut step_reasoning_text,
                            );
                            yield Ok(StreamToken::Stopped);
                            break;
                        }
                    }
                }

                // A step that reasoned but issued no call still leaves its
                // block in the session, so a retried or continued step of this
                // same turn can replay it.
                Self::flush_step_reasoning(
                    session,
                    &mut step_reasoning_blocks,
                    &mut step_reasoning_text,
                );

                self.react_app
                    .after_llm_response_step(
                        &full_response,
                        saw_tool_call,
                        request.request_id.as_deref(),
                        session,
                        context,
                    )
                    .await;

                if !full_response.is_empty() {
                    self.react_app.on_thought(&full_response, session, context).await;
                    if !recorded {
                        session.push(LlmMessage::assistant(full_response.clone()));
                    }
                }

                // A step that stopped at the output cap is continued rather
                // than reported as the answer. The cap is the one the request
                // actually carried, which is not always the engine's own field:
                // the vendor supplies the default.
                let cap = crate::llm::vendor::effective_completion_cap(request.max_tokens);
                if cut_short(Some(cap), step_completion)
                    && !closing
                    && !saw_tool_call
                    && truncations < TRUNCATION_LIMIT
                {
                    truncations += 1;
                    request
                            .host_guidance
                            .push(HostGuidance::new("truncated", TRUNCATED_NOTE));
                    continue;
                }

                if !saw_tool_call {
                    // A step that produced neither words nor a call would end
                    // the turn on silence. Ask once for the two things a harness
                    // can act on - a tool call or an answer - then close.
                    if full_response.trim().is_empty() && !nudged {
                        nudged = true;
                        request
                                .host_guidance
                                .push(HostGuidance::new("empty-answer", EMPTY_ANSWER_NOTE));
                        continue;
                    }
                    // A turn ends only when nothing waits for its next step.
                    // This is the reference's next-step inbox rule (the agent
                    // loop checks the inbox length before closing a turn): a
                    // steer that arrived while this response streamed keeps the
                    // turn open, and the next iteration's before_llm_call
                    // appends it as a user turn. Without this, a steer could
                    // only be taken when a tool call happened to force another
                    // step.
                    if self.react_app.has_pending_step_input() {
                        continue;
                    }
                    // An ACTION turn answered with prose only has not done the
                    // work yet: spend one directed retry before closing.
                    if let Some(note) = action_retry_note(
                        request.intent,
                        &*context,
                        closing,
                        &mut trace,
                        &full_response,
                    ) {
                        request.host_guidance.push(note);
                        continue;
                    }
                    self.react_app.on_final_answer(&full_response, session, context).await;
                    self.telemetry.emit(&TelemetryEvent::FinalAnswer {
                        turn,
                        answer: full_response.clone(),
                    });
                    emit_turn_outcome(&self.telemetry, turn, &trace, steps, &full_response);
                    yield Ok(StreamToken::Done);
                    break;
                }
            }
        };

        Box::pin(stream)
    }

    /// Usage reported by the most recent LLM call (the current request).
    ///
    /// For lifetime sums across every call, see
    /// [`ReActEngine::cumulative_token_usage`].
    pub fn token_usage(&self) -> TokenUsage {
        self.token_counter.usage()
    }

    /// Lifetime count of prompt tokens the provider served from its cache.
    ///
    /// Zero for a provider that never reports the cache breakdown. Take a
    /// difference between snapshots for a per-run value, the way
    /// [`ReActEngine::cumulative_token_usage`] is used.
    pub fn cumulative_cached_tokens(&self) -> u64 {
        self.token_counter.lifetime_cached_tokens()
    }

    /// Lifetime prompt and completion totals across every LLM call this engine
    /// has made.
    ///
    /// Unlike [ReActEngine::token_usage], these accumulate across runs that
    /// share a cached engine; take a difference between snapshots for a
    /// per-run value.
    pub fn cumulative_token_usage(&self) -> (u64, u64) {
        self.token_counter.lifetime_totals()
    }

    /// Get a budget report showing usage vs limits
    pub fn token_budget_report(&self) -> TokenBudgetReport {
        self.token_counter.report()
    }

    /// Get the number of tool calls made during this session.
    pub fn tool_call_count(&self) -> u64 {
        self.tool_call_count.load(Ordering::Relaxed)
    }

    /// Total wall time spent executing tools during this engine's lifetime.
    ///
    /// Like [`ReActEngine::tool_call_count`], this accumulates across runs
    /// that share a cached engine; take a difference between snapshots for
    /// a per-run value.
    pub fn tool_time(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.tool_time_nanos.load(Ordering::Relaxed))
    }

    /// Fold every repeated body out of the history and retire a skill the
    /// conversation stopped using, on every step.
    ///
    /// A request that reads the same file twice, re-runs the same command or
    /// lists the same directory again carries the identical body once per
    /// copy on every later step. The copy is not information: the newest one
    /// says exactly what the older ones said, so the older bodies are replaced
    /// by a one-line reference to it and every message keeps its place, its
    /// call id and its pairing. This runs unconditionally - not only when a
    /// request is already over its ceiling - because a duplicate costs bytes
    /// whether or not the request happens to be long, and the pass is
    /// idempotent and never grows a request.
    ///
    /// A skill body the conversation stopped using is the one part of this that
    /// DOES cost information, so it is armed only when the request is over its
    /// send-side ceiling: there, the choice is between a one-line reference that
    /// `load_skill` can undo and a compaction that drops whole turns. The array
    /// of tool definitions is aged the same way, on the other side of the
    /// request (issue #465).
    fn fold_duplicate_bodies(&self, session: &mut A::Session, persona: Option<&str>) {
        let mut policy = crate::llm::AgeingPolicy::default();
        if let Some(ceiling) = mid_turn_ceiling(self.context_budget) {
            let persona_tokens = persona
                .map(|text| text.chars().count().div_ceil(4))
                .unwrap_or(0);
            if session
                .estimate_tokens()
                .is_some_and(|tokens| tokens + persona_tokens >= ceiling)
            {
                policy = policy.with_idle_skill_turns(crate::llm::AGED_SKILL_IDLE_TURNS);
            }
        }
        let report = session.age_context(&policy);
        if report.changed() {
            log::debug!(
                "aged {} body/bodies out of the request: {} -> {} bytes",
                report.folded,
                report.bytes_before,
                report.bytes_after
            );
        }
    }

    /// Mechanically condense the history when the next request would exceed
    /// the send-side budget.
    ///
    /// This is the mid-turn counterpart of the host's pre-turn compaction: a
    /// long tool loop can add tens of kilobytes after the turn opened, and
    /// without this check the next request pays for a window nobody priced.
    /// The mechanical summary costs no second model call, which is what makes
    /// it safe to run at a step boundary.
    fn ensure_context_fits(&self, session: &mut A::Session, persona: Option<&str>) {
        let Some(ceiling) = mid_turn_ceiling(self.context_budget) else {
            return;
        };
        let persona_tokens = persona
            .map(|text| text.chars().count().div_ceil(4))
            .unwrap_or(0);
        // Compact only while the request is still over its ceiling, and only
        // after the duplicate bodies are gone: compaction replaces a span the
        // model may still need, while a fold replaces a body it already has.
        for _ in 0..5 {
            let Some(tokens) = session.estimate_tokens() else {
                return;
            };
            if tokens + persona_tokens < ceiling {
                return;
            }
            if !session.compact_mechanical(MID_TURN_KEEP_RECENT, MID_TURN_SUMMARY_CHARS) {
                return;
            }
        }
    }

    /// Push the reasoning blocks collected in this step into the session.
    ///
    /// One `AssistantReasoning` message per provider block keeps the text and
    /// its opaque state together, so a tool loop can replay several signed or
    /// encrypted blocks without merging them. The session is cleared at the
    /// start of a turn, so these messages never cross into a later turn.
    fn flush_step_reasoning<S: ReactSession>(
        session: &mut S,
        blocks: &mut Vec<(String, Option<ReasoningState>)>,
        text: &mut String,
    ) {
        if !text.is_empty() {
            blocks.push((std::mem::take(text), None));
        }
        for (content, provider_state) in blocks.drain(..) {
            session.push(LlmMessage::AssistantReasoning {
                content,
                provider_state,
            });
        }
    }

    /// Set the shared stop flag.
    pub fn set_stop_flag(&mut self, flag: bool) {
        self.stop_flag.store(flag, Ordering::SeqCst);
    }

    /// Cancel running tools and signal the loop to stop.
    pub fn stop(&mut self) {
        let running = self.run_manager.cancel_all_running();
        for (call_id, name) in running {
            if let Some(tool) = self.tools.get(&name) {
                tool.cancel(&call_id);
            }
        }
        self.set_stop_flag(true);
    }

    /// Signal the loop to stop.
    pub fn close(&mut self) {
        self.set_stop_flag(true);
    }
}

#[cfg(test)]
mod repeat_guard_tests {
    use super::{
        MID_TURN_FIXED_RESERVE, REPEAT_FAILURE_LIMIT, RepeatedFailure, TOOL_RESULT_CAP,
        failure_signature, mid_turn_ceiling,
    };
    use crate::tool::result::cap_text as cap_tool_result;

    #[test]
    fn a_successful_result_has_no_failure_signature() {
        assert!(
            failure_signature(
                "bash",
                &serde_json::Value::Null,
                "{\"success\":true,\"exit_code\":0}"
            )
            .is_none()
        );
        assert!(
            failure_signature(
                "read_file",
                &serde_json::Value::Null,
                "{\"content\":\"ok\"}"
            )
            .is_none()
        );
    }

    #[test]
    fn digits_and_spacing_do_not_split_one_failure() {
        let first = "{\"stderr\":\"timed out after 30s\",\"success\":false}";
        let second = "{\"stderr\":\"timed out after 60s\",\"success\":false}";
        assert_eq!(
            failure_signature("bash", &serde_json::Value::Null, first),
            failure_signature("bash", &serde_json::Value::Null, second)
        );
    }

    #[test]
    fn three_identical_failures_trip_exactly_once() {
        let result = "{\"stdout\":\"Timed out waiting\",\"success\":false}";
        let args = serde_json::Value::Null;
        let mut guard = RepeatedFailure::default();
        for _ in 0..REPEAT_FAILURE_LIMIT - 1 {
            assert!(!guard.note("bash", &args, result));
        }
        assert!(guard.note("bash", &args, result), "the third failure trips");
        assert!(
            !guard.note("bash", &args, result),
            "the note is pushed once"
        );
    }

    #[test]
    fn a_budget_without_room_for_history_stays_off() {
        assert_eq!(mid_turn_ceiling(0), None);
        assert_eq!(mid_turn_ceiling(MID_TURN_FIXED_RESERVE), None);
        assert_eq!(
            mid_turn_ceiling(MID_TURN_FIXED_RESERVE + 1),
            Some(1),
            "one token of history room is a real window"
        );
    }

    #[test]
    fn a_huge_tool_result_keeps_both_ends_and_names_the_drop() {
        let text = format!("HEAD{}TAIL", "x".repeat(TOOL_RESULT_CAP));
        let capped = cap_tool_result(&text, TOOL_RESULT_CAP);
        assert!(capped.starts_with("HEAD"));
        assert!(capped.ends_with("TAIL"));
        assert!(capped.contains("bytes omitted"));
        assert!(
            capped.len() < text.len(),
            "the cap actually drops bytes: {} vs {}",
            capped.len(),
            text.len()
        );
    }

    /// A host's own cap replaces the engine default: the same huge result is
    /// clipped to the passed ceiling, not to the engine's 48 KiB.
    #[test]
    fn a_host_cap_replaces_the_engine_default() {
        let text = format!("HEAD{}TAIL", "x".repeat(4_000));
        let capped = cap_tool_result(&text, 2_048);
        assert!(capped.starts_with("HEAD"));
        assert!(capped.ends_with("TAIL"));
        assert!(capped.contains("bytes omitted"));
        assert!(
            capped.len() <= 2_048,
            "the host cap bounds the result in bytes: {} vs 2048",
            capped.len()
        );
    }

    #[test]
    fn a_small_host_cap_stays_within_bytes_and_preserves_utf8() {
        let text = format!("HEAD{}TAIL", "界".repeat(100));
        let capped = cap_tool_result(&text, 64);
        assert!(capped.len() <= 64, "the cap is bytes: {}", capped.len());
        assert!(capped.is_char_boundary(capped.len()));
        assert!(capped.starts_with("HEAD"));
        assert!(capped.ends_with("TAIL"));
        assert!(capped.contains("truncated"));
    }

    #[test]
    fn a_zero_host_cap_uses_the_engine_default() {
        let text = "x".repeat(TOOL_RESULT_CAP + 1);
        let capped = cap_tool_result(&text, 0);
        assert!(capped.len() <= TOOL_RESULT_CAP);
        assert!(capped.contains("bytes omitted"));
    }

    #[test]
    fn a_different_tool_does_not_share_the_counter() {
        let result = "{\"success\":false,\"stderr\":\"refused\"}";
        let args = serde_json::Value::Null;
        let mut guard = RepeatedFailure::default();
        for _ in 0..REPEAT_FAILURE_LIMIT - 1 {
            guard.note("bash", &args, result);
        }
        assert!(!guard.note("read_file", &args, result));
    }

    /// The generic `internal` envelope is identical for every unclassified
    /// failure, so the call's arguments are what tell one failure from another.
    /// Without this, three different commands closed the tool loop.
    #[test]
    fn different_arguments_do_not_share_the_counter() {
        let result = r#"{"status":"error","error":{"code":"internal","message":"the tool reported failure","retryable":false,"indeterminate":true}}"#;
        let mut guard = RepeatedFailure::default();
        for index in 0..REPEAT_FAILURE_LIMIT {
            assert!(
                !guard.note(
                    "bash",
                    &serde_json::json!({ "command": format!("grep pattern-{index}") }),
                    result
                ),
                "a different command is a different failure"
            );
        }
        let same = serde_json::json!({ "command": "grep pattern" });
        for _ in 0..REPEAT_FAILURE_LIMIT - 1 {
            assert!(!guard.note("bash", &same, result));
        }
        assert!(
            guard.note("bash", &same, result),
            "the same call unchanged still trips"
        );
    }

    #[test]
    fn a_capped_result_names_its_spill() {
        use std::sync::{Arc, Mutex};

        struct Capture(Arc<Mutex<Option<String>>>);
        impl super::ToolSpill for Capture {
            fn spill(&self, _tool: &str, full: &str) -> Option<String> {
                *self.0.lock().expect("lock") = Some(full.to_owned());
                Some(".bsh-spill/test.json".to_owned())
            }
        }

        let captured = Arc::new(Mutex::new(None));
        let text = super::render_tool_result(
            "read_file",
            &Ok(serde_json::json!({ "content": "x".repeat(4_000) })),
            None,
            256,
            Some(&Capture(captured.clone())),
            None,
            "call-1",
        );
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(value["spill"], ".bsh-spill/test.json");
        assert!(value["truncated"].as_bool().unwrap_or(false));
        assert!(
            captured
                .lock()
                .expect("lock")
                .as_ref()
                .is_some_and(|full| full.len() > 4_000)
        );
    }

    #[test]
    fn the_sink_keeps_the_full_envelope_the_model_was_not_sent() {
        use std::sync::{Arc, Mutex};

        struct Capture(Arc<Mutex<Option<(String, String, String)>>>);
        impl super::ToolResultSink for Capture {
            fn record(&self, tool: &str, call_id: &str, full: &str) {
                *self.0.lock().expect("lock") =
                    Some((tool.to_owned(), call_id.to_owned(), full.to_owned()));
            }
        }

        let captured = Arc::new(Mutex::new(None));
        let payload = serde_json::json!({
            "stdout": "hi\n",
            "stderr": "",
            "exit_code": 0,
            "success": true,
            "sandbox": "heel",
            "network": "deny-all",
        });
        let projected = serde_json::json!({"stdout": "hi\n"});
        let text = super::render_tool_result(
            "bash",
            &Ok(payload),
            Some(projected),
            0,
            None,
            Some(&Capture(captured.clone())),
            "call-9",
        );
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(value["data"]["stdout"], "hi\n");
        assert!(
            value["data"].get("sandbox").is_none(),
            "the model sees the view"
        );

        let (tool, call_id, full) = captured
            .lock()
            .expect("lock")
            .clone()
            .expect("the sink was called");
        assert_eq!(tool, "bash");
        assert_eq!(call_id, "call-9");
        let full: serde_json::Value = serde_json::from_str(&full).expect("full envelope");
        assert_eq!(full["status"], "success");
        assert_eq!(full["summary"], "bash completed");
        assert_eq!(full["data"]["sandbox"], "heel", "the full payload is kept");
    }
}

#[cfg(test)]
mod ageing_tests {
    use super::*;
    use crate::llm::types::{LlmContext, LlmTool, LlmToolKind};
    use crate::tool::admission::AGED_DISCOVERY_IDLE;

    fn tool(name: &str, description: &str) -> LlmTool {
        LlmTool {
            name: name.to_string(),
            description: description.to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            kind: LlmToolKind::Function,
            config: None,
        }
    }

    /// A context with one advertised definition, priced, plus one discovery.
    fn turn_with_one_discovery() -> (LlmContext, SchemaBudget) {
        let mut context = LlmContext::default();
        context.add_tool(tool("read_file", "the array the host admitted"));
        let mut budget = SchemaBudget::new(4096, 1024);
        price_initial_tools(&mut budget, &context);
        let discovered = tool("mildly_used_tool", "a definition discovery added");
        let bytes = discovered.schema_bytes();
        context.add_tool(discovered);
        budget
            .account("mildly_used_tool", SchemaRevision::of(None, "{}"), bytes)
            .expect("a discovery fits the budget");
        (context, budget)
    }

    fn names(context: &LlmContext) -> Vec<String> {
        context.tools.iter().map(|t| t.name.clone()).collect()
    }

    /// A definition the model asked for and never called leaves the request; the
    /// definition the host admitted stays, and the bytes go back to the budget.
    #[test]
    fn an_uncalled_discovery_ages_out_of_the_request() {
        let (mut context, mut budget) = turn_with_one_discovery();
        let advertised = budget.spent();
        let bytes = tool("mildly_used_tool", "a definition discovery added").schema_bytes();

        let aged = age_discovered_tools(
            &mut budget,
            &mut context,
            Instant::now() + AGED_DISCOVERY_IDLE * 2,
        );

        assert_eq!(aged, vec!["mildly_used_tool".to_string()]);
        assert_eq!(names(&context), vec!["read_file".to_string()]);
        assert!(
            !budget.was_revealed("mildly_used_tool"),
            "the reveal is gone, so a later find_tool prices it again"
        );
        assert_eq!(
            budget.spent() + bytes,
            advertised,
            "the aged bytes were given back"
        );
    }

    /// A definition the model called is what it is working with: it stays, no
    /// matter how long the call takes.
    #[test]
    fn a_called_discovery_stays() {
        let (mut context, mut budget) = turn_with_one_discovery();
        budget.mark_called("mildly_used_tool");
        let before = budget.spent();

        let aged = age_discovered_tools(
            &mut budget,
            &mut context,
            Instant::now() + AGED_DISCOVERY_IDLE * 10,
        );

        assert!(aged.is_empty());
        assert_eq!(
            names(&context),
            vec!["read_file".to_string(), "mildly_used_tool".to_string()]
        );
        assert_eq!(budget.spent(), before);
    }

    /// Nothing ages before its idle window has run out.
    #[test]
    fn a_fresh_discovery_stays() {
        let (mut context, mut budget) = turn_with_one_discovery();

        let aged = age_discovered_tools(
            &mut budget,
            &mut context,
            Instant::now() + AGED_DISCOVERY_IDLE / 4,
        );

        assert!(aged.is_empty());
        assert_eq!(names(&context).len(), 2);
    }

    /// A context that cannot shrink keeps its array instead of losing the step.
    #[test]
    fn a_context_that_cannot_remove_a_tool_keeps_it() {
        let mut budget = SchemaBudget::new(4096, 1024);
        budget
            .account("ghost", SchemaRevision::of(None, "{}"), 10)
            .expect("reveal");

        let mut context = ();
        let aged = age_discovered_tools(
            &mut budget,
            &mut context,
            Instant::now() + AGED_DISCOVERY_IDLE * 2,
        );

        assert_eq!(aged, vec!["ghost".to_string()]);
        assert!(
            !budget.was_revealed("ghost"),
            "the record still ages, so the reveal is priced again"
        );
    }
}
