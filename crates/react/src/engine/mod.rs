//! The ReAct engine: an LLM loop with tools, skills, streaming, and telemetry.

use crate::llm::types::{HostGuidance, ReactContext, ReactSession, load_skill_tool};
use crate::llm::vendor::responses::{ResponsesContentPart, ResponsesItem};
use crate::llm::{
    ActionIntent, LlmClient, LlmError, LlmMessage, LlmRequest, LlmResponse, ReasoningState,
    StreamToken,
};
use crate::resilience::{ReActResilience, ResilienceError};
use crate::runtime::{HookDecision, ReActApp};
use crate::safety::RecoveryAction;
use crate::telemetry::{Telemetry, TelemetryEvent, TokenBudgetReport, TokenCounter, TokenUsage};
use crate::tool::registry::{FnTool, ToolVariant};
use crate::tool::result::ToolResult;
use crate::tool::{Tool, ToolRegistry};
use async_stream::stream;
use bus::Bus;
use dashmap::DashMap;
use futures::{Stream, StreamExt};

/// How many calls of one batch run at once.
pub const TOOL_BATCH_CONCURRENCY: usize = 8;
use log::info;
use serde_json::Value;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use thiserror::Error;
use tokio::time::{Duration, timeout};
use uuid::Uuid;

mod builder;
mod decision_hooks;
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
pub const STEP_GUARD_NOTE: &str = "You have reached this turn's step budget, so no further tool calls will run. Reply in plain text now: what you established, what is still incomplete, and the next concrete step. Do not call any tools.";

/// What the model is told when a step came back empty.
pub const EMPTY_ANSWER_NOTE: &str = "Your last reply contained no text and no tool call. Do not think further: call a tool now, or answer the reader in plain text.";

/// What the model is told when the output cap cut its reply short.
pub const TRUNCATED_NOTE: &str = "Your last reply was cut off by the output limit. Continue from exactly where you stopped: do not repeat what you already wrote, do not re-plan, and if you were still thinking, act now - call a tool or answer the reader in plain text.";

/// How many continuations one turn may spend on a cut-off reply.
const TRUNCATION_LIMIT: usize = 2;

/// How much streamed text arrives between checks for a reply that repeats
/// itself, so a narration loop is cut off while it is still short.
const DEGENERATE_CHECK_STEP: usize = 512;

/// Whether a reply stopped at the output cap rather than finishing.
fn cut_short(max_tokens: Option<u32>, completion_tokens: Option<u32>) -> bool {
    match (max_tokens, completion_tokens) {
        (Some(cap), Some(used)) if cap > 0 => used >= cap,
        _ => false,
    }
}

/// What the model is told when it answers an ACTION turn with prose only.
pub const ACTION_FIRST_NOTE: &str = "This is an ACTION turn. Your first output must be a tool call, not analysis, a plan, a promise or a question. Inspect the relevant code, run the failing command, or make the edit now; then refine from the tool result.";

/// What the model is told when an ACTION turn closes without a tool call.
pub const ACTION_NOTE: &str = "This request asks for work in the workspace, and no tool has run this turn. Do not answer with instructions, a plan or a promise. Call the tools now - inspect the relevant files, run the failing command, make the change - then report what you did and what you verified. If you genuinely cannot act, say what blocks you; never claim work you did not do.";

/// What the model is told when every tool call of an ACTION turn failed.
pub const ACTION_FAILED_NOTE: &str = "Every tool call this turn failed, so nothing was done or verified. Do not report the work as complete. Report the exact failure, what you tried and what must change in the environment; fix the cause and retry only if you can.";

/// What the model is told when the same tool failure repeats three times.
pub const REPEAT_FAILURE_NOTE: &str = "The same tool failure has repeated three times. Stop retrying it. Report the exact error, what you tried, and what must change in the environment; do not call that tool again this turn.";

/// The number of identical failures that closes the tool loop.
const REPEAT_FAILURE_LIMIT: usize = 3;

/// What the model is told when a tool exchange repeated the previous one and
/// its record was dropped: without the note the next request is byte-identical
/// to the one that produced the duplicate, so the model repeats it again.
pub const REPEAT_EXCHANGE_NOTE: &str = "You called this tool again with the same arguments and received the same result; that duplicate exchange was dropped and not recorded. Do not call it again with the same arguments: use the result already in the conversation, or act differently.";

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
const TOOL_RESULT_CAP: usize = crate::tool::result::DEFAULT_RESULT_CAP;

/// Host hook that preserves a tool result the model cap cut.
pub trait ToolSpill: Send + Sync {
    /// Persist one full tool result and return a model-readable path.
    fn spill(&self, tool: &str, full: &str) -> Option<String>;
}

/// Host hook that keeps the full result the model was not sent.
pub trait ToolResultSink: Send + Sync {
    /// Keep the full envelope for one call.
    fn record(&self, tool: &str, call_id: &str, full: &str);
}

/// Render one tool result as the shared envelope, capped for the model.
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
fn failure_signature(tool: &str, args: &Value, result: &str) -> Option<String> {
    if !ToolResult::text_is_error(result) {
        return None;
    }
    let mut signature = String::with_capacity(96);
    signature.push_str(tool);
    signature.push(':');
    signature.push_str(&call_fingerprint(args));
    signature.push(':');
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
fn call_fingerprint(args: &Value) -> String {
    use std::hash::{Hash, Hasher};
    let encoded = serde_json::to_string(args).unwrap_or_default();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    encoded.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Whether `history` already ends with this exact tool exchange: the same
/// tool, the same arguments and the same result, with nothing but assistant
/// text or reasoning since. A user turn or a different tool call between them
/// breaks the run, so only a consecutive repeat matches.
fn repeats_last_exchange(history: &[LlmMessage], name: &str, args: &Value, result: &str) -> bool {
    let result_index = history
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| match message {
            LlmMessage::Assistant { .. } | LlmMessage::AssistantReasoning { .. } => None,
            LlmMessage::ToolResult { .. } => Some(Some(index)),
            _ => Some(None),
        })
        .flatten();
    let Some(result_index) = result_index else {
        return false;
    };
    let LlmMessage::ToolResult {
        tool_call_id,
        content,
    } = &history[result_index]
    else {
        return false;
    };
    if content != result {
        return false;
    }
    for message in history[..result_index].iter().rev() {
        match message {
            LlmMessage::Assistant { .. } | LlmMessage::AssistantReasoning { .. } => continue,
            LlmMessage::AssistantToolCall {
                tool_call_id: id,
                name: call_name,
                args: call_args,
            } if id == tool_call_id => return call_name == name && call_args == args,
            _ => return false,
        }
    }
    false
}

/// The prompt overhead a mid-turn budget must leave room for.
const MID_TURN_FIXED_RESERVE: usize = 6_000;
/// The newest messages a mid-turn compaction keeps verbatim.
const MID_TURN_KEEP_RECENT: usize = 8;
/// The longest mechanical summary a mid-turn compaction writes.
const MID_TURN_SUMMARY_CHARS: usize = 4_000;

/// The history ceiling for mid-turn compaction, or none when the budget is off
/// or too small to leave a usable history window.
pub fn mid_turn_ceiling(budget: usize) -> Option<usize> {
    (budget > MID_TURN_FIXED_RESERVE).then(|| budget - MID_TURN_FIXED_RESERVE)
}

/// The `with_context_budget` value whose mid-turn ceiling is `ceiling`, so a
/// host can fold at the same prompt pressure before and during a turn.
pub fn mid_turn_budget(ceiling: usize) -> usize {
    ceiling.saturating_add(MID_TURN_FIXED_RESERVE)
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
    /// Finite limits for one run; enforced even when `max_steps` is unset.
    safety_budget: crate::safety::ExecutionBudget,
    /// Diagnostics of the most recent run, for trajectory and UI inspection.
    diagnostics: Arc<std::sync::Mutex<Option<crate::safety::RunDiagnostics>>>,
    parallel_tool_calls: bool,
    telemetry: Telemetry,
    llm_timeout_secs: u64,
    /// Retries after the first attempt when a provider failure is transient.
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
    /// Optional decision hooks; `None` keeps the original LLM and tool path.
    decision_hooks: Option<Arc<dyn crate::decision::DecisionHooks>>,
    /// Serialized bytes of the tool definitions the last model request carried;
    /// shared with the host so its meter prices the real request.
    tools_schema_chars: Arc<AtomicUsize>,
}

/// Builder for [`ReActEngine`].
pub struct ReActEngineBuilder<A: ReActApp> {
    llm: Option<Box<dyn LlmClient<A::Session, A::Context>>>,
    tools: ToolRegistry,
    max_steps: Option<usize>,
    safety_budget: crate::safety::ExecutionBudget,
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
    decision_hooks: Option<Arc<dyn crate::decision::DecisionHooks>>,
    tools_schema_chars: Arc<AtomicUsize>,
    _phantom: std::marker::PhantomData<A>,
}
/// Price every tool definition the request already carries.
fn price_initial_tools<C: ReactContext>(budget: &mut SchemaBudget, context: &C) {
    for tool in context.tools().unwrap_or_default() {
        budget.account_initial(&tool.name, tool.schema_bytes());
    }
}

/// Take the definitions the model asked for and never called out of the
/// request before the next step (issue #465).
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
fn emit_request_composition<S: ReactSession, C: ReactContext>(
    telemetry: &Telemetry,
    budget: &SchemaBudget,
    turn: u64,
    persona: Option<&str>,
    request: &LlmRequest,
    session: &S,
    context: &C,
    tools_schema_chars: &AtomicUsize,
) {
    let composition = crate::telemetry::RequestComposition::measure_with_guidance(
        persona,
        context.tools().unwrap_or_default(),
        context.skills(),
        session.history(),
        &request.input,
        &request.host_guidance,
    );
    let chars = context
        .tools()
        .map(|tools| {
            serde_json::to_string(tools)
                .map(|json| json.chars().count())
                .unwrap_or(0)
        })
        .unwrap_or(0);
    tools_schema_chars.store(chars, Ordering::Relaxed);
    telemetry.emit(&TelemetryEvent::RequestComposition {
        turn,
        composition,
        schema_spent_bytes: budget.spent(),
        schema_limit_bytes: budget.limit(),
    });
}

/// Whether a reply should be sent back to work.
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
        tools.iter().any(|tool| {
            !matches!(
                tool.name.as_str(),
                "load_skill" | "find_skill" | "find_tool"
            )
        })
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

/// Apply one recovery action to the loop state. Returns `Err` when the run
/// must stop because recovery was exhausted and the closing chance cannot help.
fn apply_recovery(
    safety: &mut crate::safety::RunSafety,
    action: RecoveryAction,
    signal: crate::safety::LoopSignal,
    request: &mut LlmRequest,
    closing: &mut bool,
) -> Result<(), ReactError> {
    match action {
        RecoveryAction::Continue => Ok(()),
        RecoveryAction::Nudge { note } => {
            request
                .host_guidance
                .push(HostGuidance::new("loop-nudge", note));
            Ok(())
        }
        RecoveryAction::Redirect { note, .. } => {
            request
                .host_guidance
                .push(HostGuidance::new("loop-redirect", note));
            Ok(())
        }
        RecoveryAction::Terminate { note } => {
            if *closing {
                safety.terminate_loop(signal.kind);
                return Err(ReactError::LoopDetected(signal));
            }
            *closing = true;
            request
                .host_guidance
                .push(HostGuidance::new("loop-terminate", note));
            Ok(())
        }
    }
}

/// Remove a duplicate schema from the model-facing result only when the
/// identical definition is already available in the live tool array. The
/// original result remains available to hooks, audit sinks and direct callers.
fn compact_discovery_result(value: &mut Value, tools: Option<&[crate::llm::LlmTool]>) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let Some(name) = object.get("name").and_then(Value::as_str) else {
        return;
    };
    let Some(parameters) = object.get("parameters") else {
        return;
    };
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !tools.is_some_and(|tools| {
        tools.iter().any(|tool| {
            tool.name == name && tool.parameters == *parameters && tool.description == description
        })
    }) {
        return;
    }
    let name = name.to_string();
    object.remove("parameters");
    object.remove("description");
    object.insert("schema_in_tools".to_string(), Value::Bool(true));
    object.insert(
        "hint".to_string(),
        Value::String(format!(
            "Call {name} if listed; otherwise find_tool by name."
        )),
    );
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
    fn result_cap_for(&self, tool: &str) -> usize {
        self.tool_result_caps
            .get(tool)
            .copied()
            .unwrap_or(self.tool_result_cap)
    }

    /// The projection of one result the model may read.
    fn model_payload(
        &self,
        tool: &str,
        result: &Result<Value, ReactError>,
        context: &A::Context,
    ) -> Option<Value> {
        result.as_ref().ok().map(|value| {
            let mut projected = self.tools.model_view(tool, value);
            if tool == "find_tool" {
                compact_discovery_result(&mut projected, context.tools());
            }
            projected
        })
    }

    /// Start configuring an engine.
    pub fn builder() -> ReActEngineBuilder<A> {
        ReActEngineBuilder::new()
    }

    /// Register a synchronous tool at runtime.
    pub fn register_tool(&self, t: Box<dyn Tool>) {
        self.tools.register_sync(t);
    }

    /// Inject the framework call id into the input JSON so the tool can
    /// observe its own call_id. The call_id is the engine's id for this
    /// invocation; tools use it together with the abort mechanism exposed by
    /// the binding layer (AbortSignal for JS, a Python-side signal object for
    /// nbos).
    fn inject_call_id(&self, input: &mut Value, call_id: &str) {
        if let Value::Object(map) = input {
            map.insert(
                crate::tool::CALL_ID_ARG.to_string(),
                Value::String(call_id.to_string()),
            );
        } else {
            // Non-object inputs (string/number) are still allowed by some
            // tools. Re-wrap as an object so we can attach the call_id.
            let original = std::mem::replace(input, Value::Null);
            *input = serde_json::json!({
                crate::tool::CALL_ID_ARG: call_id,
                "input": original,
            });
        }
    }

    /// Strip framework metadata from args before they are recorded in the
    /// session. The session is sent back to the LLM as context; if the
    /// injected call_id leaked into it, the LLM would start echoing it in its
    /// own tool-call arguments.
    fn strip_call_id(args: &Value) -> Value {
        crate::tool::without_framework_metadata(args.clone())
    }

    /// Tell the model its duplicate exchange was dropped. The history kept one
    /// copy, so the next request would otherwise be the same prompt that just
    /// produced the duplicate and the model would ask again.
    fn note_repeat_exchange(request: &mut LlmRequest, recorded: bool) {
        if !recorded {
            request
                .host_guidance
                .push(HostGuidance::new("repeat-exchange", REPEAT_EXCHANGE_NOTE));
        }
    }

    /// Record one finished tool exchange in the session, unless it repeats the
    /// exchange the history already ends with.
    ///
    /// A consecutive repeat asks the same question of the same tool and gets
    /// the same result back, so the duplicate tells the next request nothing
    /// new: it is dropped instead of recorded and the history keeps one copy.
    /// Returns whether the exchange was recorded.
    fn record_tool_exchange(
        session: &mut A::Session,
        call_id: &str,
        name: &str,
        args: Value,
        result: &str,
    ) -> bool
    where
        A::Session: ReactSession,
    {
        if let Some(history) = session.history()
            && repeats_last_exchange(history, name, &args, result)
        {
            log::debug!("dropping a repeated tool exchange: {name}");
            return false;
        }
        session.push(LlmMessage::AssistantToolCall {
            tool_call_id: call_id.to_string(),
            name: name.to_string(),
            args,
        });
        session.push(LlmMessage::tool_result(call_id, result));
        true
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
            // Exact lookups can also name an already advertised tool. Its
            // definition is already priced and must not be added a second time.
            if context.tools().is_some_and(|tools| {
                tools.iter().any(|tool| {
                    tool.name == name
                        && tool.parameters == *parameters
                        && tool.description == description
                })
            }) {
                continue;
            }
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
        let mut safety = crate::safety::RunSafety::new(self.safety_budget.clone())
            .attach(self.diagnostics.clone());
        safety.start();
        let mut thought = String::new();

        if !self.llm.replays_reasoning_across_turns(&request.model) {
            session.clear_reasoning();
        }
        session.push(LlmMessage::user(request.input.clone()));

        let mut steps = 0usize;
        let mut closing = false;
        // One directed retry when a step comes back empty (see
        // EMPTY_ANSWER_NOTE); a second blank reply ends the turn.
        let mut nudged = false;
        // Continuations spent on a reply the output cap cut short (see
        // TRUNCATED_NOTE); a turn that only ever thinks stays bounded.
        let mut truncations = 0usize;
        let mut repeated = RepeatedFailure::default();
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
                safety.cancel();
                return Err(ReactError::HookAbort(
                    "Execution stopped by user".to_string(),
                ));
            }
            if let Err(limit) = safety.begin_model_turn() {
                return Err(ReactError::BudgetExhausted(limit));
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
                &self.tools_schema_chars,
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

                        let observed_calls: Vec<(String, Value)> = message
                            .tool_calls
                            .as_ref()
                            .map(|calls| {
                                calls
                                    .iter()
                                    .filter_map(|tc| {
                                        let name = tc.function.name.clone()?;
                                        let args = tc
                                            .function
                                            .arguments
                                            .as_deref()
                                            .map(|raw| {
                                                serde_json::from_str(raw).unwrap_or_else(
                                                    |_| serde_json::json!({ "raw": raw }),
                                                )
                                            })
                                            .unwrap_or(Value::Null);
                                        Some((name, args))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let mut degenerate = false;
                        if let Some((signal, action)) = safety.observe_model_response(
                            message.content.as_deref().unwrap_or_default(),
                            &observed_calls,
                        ) {
                            degenerate = signal.kind == crate::safety::LoopKind::Degenerate;
                            apply_recovery(
                                &mut safety,
                                action,
                                signal,
                                &mut request,
                                &mut closing,
                            )?;
                        }

                        // Text that repeated itself is neither a thought nor an
                        // answer: it never reaches the session.
                        let mut recorded = false;
                        if !degenerate
                            && let Some(content) = &message.content
                            && !content.trim().is_empty()
                        {
                            session.push(LlmMessage::assistant(content.clone()));
                            recorded = true;
                        }

                        if let Some(tool_calls) = message.tool_calls.as_ref().filter(|_| !closing) {
                            let mut batch: Vec<(String, String, serde_json::Value)> = Vec::new();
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

                            let mut decision_gates: Vec<Option<String>> =
                                Vec::with_capacity(batch.len());
                            for (name, call_id, args) in &batch {
                                let observed = hook_names
                                    .get(call_id)
                                    .map(String::as_str)
                                    .unwrap_or(name.as_str());
                                decision_gates.push(
                                    self.apply_action_safety(
                                        &request,
                                        observed,
                                        &Self::strip_call_id(args),
                                        Some(turn),
                                        context,
                                    )
                                    .await,
                                );
                            }

                            let mut gates: Vec<Option<String>> = Vec::with_capacity(batch.len());
                            for (index, (name, call_id, args)) in batch.iter().enumerate() {
                                if let Some(reason) = decision_gates.get(index).cloned().flatten() {
                                    gates.push(Some(reason));
                                    continue;
                                }
                                match safety.begin_tool_call(
                                    call_id,
                                    name,
                                    &Self::strip_call_id(args),
                                ) {
                                    Ok(crate::safety::ToolDecision::Run) => gates.push(None),
                                    Ok(crate::safety::ToolDecision::Skipped { reason }) => {
                                        gates.push(Some(reason));
                                    }
                                    Err(limit) => return Err(ReactError::BudgetExhausted(limit)),
                                }
                            }

                            let results: Vec<Result<serde_json::Value, ReactError>> = if self
                                .parallel_tool_calls
                                && batch.len() > 1
                            {
                                let batch_started = Instant::now();
                                let this: &Self = &*self;
                                let window = std::sync::Arc::new(tokio::sync::Semaphore::new(
                                    TOOL_BATCH_CONCURRENCY,
                                ));
                                let joined =
                                    futures::future::join_all(batch.iter_mut().zip(gates).map(
                                        |(entry, gate): (
                                            &mut (String, String, serde_json::Value),
                                            Option<String>,
                                        )| {
                                            let window = window.clone();
                                            let (name, call_id, args) =
                                                (&entry.0, &entry.1, &mut entry.2);
                                            async move {
                                                if let Some(reason) = gate {
                                                    return Err(ReactError::ToolError(reason));
                                                }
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
                                for ((name, call_id, args), gate) in batch.iter_mut().zip(gates) {
                                    if let Some(reason) = gate {
                                        out.push(Err(ReactError::ToolError(reason)));
                                        continue;
                                    }
                                    let tool_started = Instant::now();
                                    let result = self.run_tool_resilient(name, args, call_id).await;
                                    self.tool_call_count.fetch_add(1, Ordering::Relaxed);
                                    self.tool_time_nanos.fetch_add(
                                        tool_started.elapsed().as_nanos() as u64,
                                        Ordering::Relaxed,
                                    );
                                    out.push(result);
                                }
                                out
                            };

                            for ((name, call_id, args), mut result) in
                                batch.into_iter().zip(results)
                            {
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

                                let projected = self.model_payload(&observed, &result, context);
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
                                if let Some(signal) =
                                    safety.finish_tool_call(&call_id, &result_text, result.is_ok())
                                {
                                    let action = safety.recover(&signal);
                                    apply_recovery(
                                        &mut safety,
                                        action,
                                        signal,
                                        &mut request,
                                        &mut closing,
                                    )?;
                                }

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
                                }
                                let recorded = Self::record_tool_exchange(
                                    session,
                                    &call_id,
                                    &name,
                                    Self::strip_call_id(&args),
                                    &result_text,
                                );
                                Self::note_repeat_exchange(&mut request, recorded);
                                let failure_text = result_text;
                                if repeated.note(
                                    &observed,
                                    &Self::strip_call_id(&args),
                                    &failure_text,
                                ) {
                                    self.advise_loop_progress(
                                        context.session_id(),
                                        &format!("Repeated failure in {observed}"),
                                    )
                                    .await;
                                    closing = true;
                                    request.host_guidance.push(HostGuidance::new(
                                        "repeat-failure",
                                        REPEAT_FAILURE_NOTE,
                                    ));
                                }
                            }
                        }

                        // A reply that repeated itself is not the answer: the
                        // turn asks again under the guidance it was given.
                        if degenerate {
                            if closing {
                                safety.terminate_loop(crate::safety::LoopKind::Degenerate);
                                break 'turn;
                            }
                            continue 'turn;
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
                        if finish == Some("length") && !closing && truncations < TRUNCATION_LIMIT {
                            truncations += 1;
                            request
                                .host_guidance
                                .push(HostGuidance::new("truncated", TRUNCATED_NOTE));
                            continue 'turn;
                        }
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
                            safety.complete();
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

                    let observed_text = rsp
                        .output
                        .iter()
                        .filter_map(|item| match item {
                            ResponsesItem::Message { content, .. } => Some(
                                content
                                    .iter()
                                    .filter_map(|part| match part {
                                        ResponsesContentPart::OutputText { text, .. } => {
                                            Some(text.as_str())
                                        }
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>()
                                    .join(""),
                            ),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let observed_calls: Vec<(String, Value)> = rsp
                        .output
                        .iter()
                        .filter_map(|item| match item {
                            ResponsesItem::FunctionCall {
                                name, arguments, ..
                            } => Some((
                                name.clone(),
                                serde_json::from_str(arguments)
                                    .unwrap_or_else(|_| serde_json::json!({ "raw": arguments })),
                            )),
                            _ => None,
                        })
                        .collect();
                    let mut degenerate = false;
                    if let Some((signal, action)) =
                        safety.observe_model_response(&observed_text, &observed_calls)
                    {
                        degenerate = signal.kind == crate::safety::LoopKind::Degenerate;
                        apply_recovery(&mut safety, action, signal, &mut request, &mut closing)?;
                    }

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

                                let gate = match safety.begin_tool_call(
                                    &call_id,
                                    &observed,
                                    &Self::strip_call_id(&args),
                                ) {
                                    Ok(crate::safety::ToolDecision::Run) => None,
                                    Ok(crate::safety::ToolDecision::Skipped { reason }) => {
                                        Some(reason)
                                    }
                                    Err(limit) => return Err(ReactError::BudgetExhausted(limit)),
                                };
                                let tool_started = Instant::now();
                                let mut result = match gate {
                                    Some(reason) => Err(ReactError::ToolError(reason)),
                                    None => {
                                        self.run_tool_resilient(&name, &mut args, &call_id).await
                                    }
                                };
                                if result.is_ok() {
                                    self.schema_budget.mark_called(&observed);
                                }
                                self.tool_call_count.fetch_add(1, Ordering::Relaxed);
                                self.tool_time_nanos.fetch_add(
                                    tool_started.elapsed().as_nanos() as u64,
                                    Ordering::Relaxed,
                                );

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

                                let projected = self.model_payload(&observed, &result, context);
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
                                if let Some(signal) =
                                    safety.finish_tool_call(&call_id, &result_text, result.is_ok())
                                {
                                    let action = safety.recover(&signal);
                                    apply_recovery(
                                        &mut safety,
                                        action,
                                        signal,
                                        &mut request,
                                        &mut closing,
                                    )?;
                                }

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
                                }
                                let recorded = Self::record_tool_exchange(
                                    session,
                                    &call_id,
                                    &name,
                                    Self::strip_call_id(&args),
                                    &result_text,
                                );
                                Self::note_repeat_exchange(&mut request, recorded);
                                let failure_text = result_text;
                                if repeated.note(
                                    &observed,
                                    &Self::strip_call_id(&args),
                                    &failure_text,
                                ) {
                                    self.advise_loop_progress(
                                        context.session_id(),
                                        &format!("Repeated failure in {observed}"),
                                    )
                                    .await;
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
                        // A reply that repeated itself is not the answer: the
                        // turn asks again under the guidance it was given.
                        if degenerate {
                            if closing {
                                safety.terminate_loop(crate::safety::LoopKind::Degenerate);
                                break 'turn;
                            }
                            continue 'turn;
                        }
                        if !assistant_text.is_empty() {
                            thought = assistant_text.trim().to_string();
                            if let Some(pos) = thought.find("Final Answer:") {
                                thought =
                                    thought[(pos + "Final Answer:".len())..].trim().to_string();
                            }
                            self.react_app.on_thought(&thought, session, context).await;
                            session.push(LlmMessage::assistant(thought.clone()));
                        }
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
                        safety.complete();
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
        safety.complete();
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

        if !self.llm.replays_reasoning_across_turns(&request.model) {
            session.clear_reasoning();
        }
        session.push(LlmMessage::user(request.input.clone()));

        let stream = stream! {
            let mut safety = crate::safety::RunSafety::new(self.safety_budget.clone())
                .attach(self.diagnostics.clone());
            safety.start();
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
            self.apply_tool_ranking(&request, turn, context).await;
            let mut trace = TurnTrace::new(request.intent, &*context);
            let mut step_reasoning_blocks: Vec<(String, Option<ReasoningState>)> = Vec::new();
            let mut step_reasoning_text = String::new();
            let mut step_calls: Vec<(String, Value)> = Vec::new();

            'turn: loop {
                if self.stop_flag.load(Ordering::SeqCst) {
                    safety.cancel();
                    yield Err(ReactError::HookAbort("Execution stopped by user".to_string()));
                    break;
                }
                if let Err(limit) = safety.begin_model_turn() {
                    yield Err(ReactError::BudgetExhausted(limit));
                    break;
                }

                if self.max_steps.is_some_and(|bound| steps >= bound) {
                    if closing {
                        safety.complete();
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
                    &self.tools_schema_chars,
                );

                let llm_stream = match self.call_llm_stream(persona.clone(),request.clone(), session, context).await {
                    Ok(s) => s,
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                };
                request.host_guidance.clear();

                futures::pin_mut!(llm_stream);
                let mut full_response = String::new();
                let mut saw_tool_call = false;
                step_calls.clear();
                // Whether the words collected so far already reached the session.
                let mut recorded = false;
                let mut step_completion: Option<u32> = None;
                // Where the next degeneration check falls.
                let mut next_degenerate_check = DEGENERATE_CHECK_STEP;

                while let Some(item) = llm_stream.next().await {
                    match item {
                        Ok(StreamToken::Text(text)) => {
                            full_response.push_str(&text);
                            if full_response.len() >= next_degenerate_check {
                                next_degenerate_check =
                                    full_response.len() + DEGENERATE_CHECK_STEP;
                                if crate::safety::degenerate_repeats(&full_response).is_some() {
                                    // Narration that repeats itself never
                                    // becomes an answer: stop paying for the
                                    // rest of the stream and drop it below.
                                    break;
                                }
                            }
                            yield Ok(StreamToken::Text(text));
                        }
                        Ok(StreamToken::ReasoningContent(text)) => {
                            step_reasoning_text.push_str(&text);
                            yield Ok(StreamToken::ReasoningContent(text));
                        }
                        Ok(StreamToken::ReasoningState(state)) => {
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
                            let cached = usage.cached_tokens().unwrap_or(0);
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
                            if closing {
                                continue;
                            }
                            Self::flush_step_reasoning(
                                session,
                                &mut step_reasoning_blocks,
                                &mut step_reasoning_text,
                            );
                            saw_tool_call = true;
                            step_calls.push((name.clone(), Self::strip_call_id(&args)));
                            trace.note_tool_call(steps);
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
                            let gate = match safety.begin_tool_call(
                                &call_id,
                                &observed,
                                &Self::strip_call_id(&args),
                            ) {
                                Ok(crate::safety::ToolDecision::Run) => None,
                                Ok(crate::safety::ToolDecision::Skipped { reason }) => {
                                    Some(reason)
                                }
                                Err(limit) => {
                                    yield Err(ReactError::BudgetExhausted(limit));
                                    break 'turn;
                                }
                            };
                            let decision_block = self
                                .apply_action_safety(
                                    &request,
                                    &observed,
                                    &Self::strip_call_id(&args),
                                    Some(turn),
                                    context,
                                )
                                .await;
                            let tool_started = Instant::now();
                            let mut result = if let Some(reason) = decision_block {
                                Err(ReactError::ToolError(reason))
                            } else if let Some(reason) = gate {
                                Err(ReactError::ToolError(reason))
                            } else if name == "load_skill" {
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
                            let projected = self.model_payload(&observed, &result, context);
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
                            if let Some(signal) =
                                safety.finish_tool_call(&call_id, &result_text, result.is_ok())
                            {
                                let action = safety.recover(&signal);
                                if let Err(error) = apply_recovery(
                                    &mut safety,
                                    action,
                                    signal,
                                    &mut request,
                                    &mut closing,
                                ) {
                                    yield Err(error);
                                    break 'turn;
                                }
                            }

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

                            let recorded = Self::record_tool_exchange(
                                session,
                                &call_id,
                                &name,
                                Self::strip_call_id(&args),
                                &result_text,
                            );
                            Self::note_repeat_exchange(&mut request, recorded);
                            if repeated.note(&observed, &Self::strip_call_id(&args), &result_text) {
                                self.advise_loop_progress(
                                    context.session_id(),
                                    &format!("Repeated failure in {observed}"),
                                ).await;
                                closing = true;
                                request
                                        .host_guidance
                                        .push(HostGuidance::new("repeat-failure", REPEAT_FAILURE_NOTE));
                            }
                        }
                        Err(e) => {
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

                let mut degenerate = false;
                if let Some((signal, action)) =
                    safety.observe_model_response(&full_response, &step_calls)
                {
                    degenerate = signal.kind == crate::safety::LoopKind::Degenerate;
                    if let Err(error) = apply_recovery(
                        &mut safety,
                        action,
                        signal,
                        &mut request,
                        &mut closing,
                    ) {
                        yield Err(error);
                        break 'turn;
                    }
                }

                if degenerate {
                    // The reply repeated itself instead of answering it: it is
                    // neither the thought nor the answer, so it is dropped and
                    // the guidance steers one fresh reply. A step that also
                    // called a tool keeps its results.
                    full_response.clear();
                    if !saw_tool_call {
                        if closing {
                            safety.terminate_loop(crate::safety::LoopKind::Degenerate);
                            yield Ok(StreamToken::Done);
                            break 'turn;
                        }
                        continue 'turn;
                    }
                }

                if !full_response.is_empty() {
                    self.react_app.on_thought(&full_response, session, context).await;
                    if !recorded {
                        session.push(LlmMessage::assistant(full_response.clone()));
                    }
                }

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
                    if full_response.trim().is_empty() && !nudged {
                        nudged = true;
                        request
                                .host_guidance
                                .push(HostGuidance::new("empty-answer", EMPTY_ANSWER_NOTE));
                        continue;
                    }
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
                    safety.complete();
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
    pub fn token_usage(&self) -> TokenUsage {
        self.token_counter.usage()
    }

    /// Lifetime count of prompt tokens the provider served from its cache.
    pub fn cumulative_cached_tokens(&self) -> u64 {
        self.token_counter.lifetime_cached_tokens()
    }

    /// Lifetime prompt and completion totals across every LLM call this engine
    /// has made.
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
    pub fn tool_time(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.tool_time_nanos.load(Ordering::Relaxed))
    }

    /// Fold every repeated body out of the history and retire a skill the
    /// conversation stopped using, on every step.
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
    fn ensure_context_fits(&self, session: &mut A::Session, persona: Option<&str>) {
        let Some(ceiling) = mid_turn_ceiling(self.context_budget) else {
            return;
        };
        let persona_tokens = persona
            .map(|text| text.chars().count().div_ceil(4))
            .unwrap_or(0);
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

    /// Diagnostics of the most recent run, for trajectory and UI surfaces.
    pub fn last_diagnostics(&self) -> Option<crate::safety::RunDiagnostics> {
        self.diagnostics.lock().ok().and_then(|guard| guard.clone())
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
        failure_signature, mid_turn_budget, mid_turn_ceiling,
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
        assert_eq!(
            mid_turn_ceiling(mid_turn_budget(100_000)),
            Some(100_000),
            "a host hands its ceiling in and the engine folds at that size"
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
mod exchange_dedupe_tests {
    use super::repeats_last_exchange;
    use crate::llm::LlmMessage;
    use serde_json::{Value, json};

    fn call(id: &str, name: &str, args: Value) -> LlmMessage {
        LlmMessage::assistant_tool_call(id, name, args)
    }

    fn result(id: &str, content: &str) -> LlmMessage {
        LlmMessage::tool_result(id, content)
    }

    #[test]
    fn the_same_query_and_result_recorded_twice_is_a_repeat() {
        let history = vec![
            LlmMessage::user_text("go"),
            call("call-1", "read_file", json!({ "path": "a.rs" })),
            result("call-1", "{\"data\":\"same\"}"),
        ];
        assert!(repeats_last_exchange(
            &history,
            "read_file",
            &json!({ "path": "a.rs" }),
            "{\"data\":\"same\"}"
        ));
    }

    #[test]
    fn a_different_argument_result_or_tool_is_not_a_repeat() {
        let history = vec![
            LlmMessage::user_text("go"),
            call("call-1", "read_file", json!({ "path": "a.rs" })),
            result("call-1", "{\"data\":\"same\"}"),
        ];
        assert!(!repeats_last_exchange(
            &history,
            "read_file",
            &json!({ "path": "b.rs" }),
            "{\"data\":\"same\"}"
        ));
        assert!(!repeats_last_exchange(
            &history,
            "read_file",
            &json!({ "path": "a.rs" }),
            "{\"data\":\"other\"}"
        ));
        assert!(!repeats_last_exchange(
            &history,
            "find_tool",
            &json!({ "path": "a.rs" }),
            "{\"data\":\"same\"}"
        ));
    }

    /// The model's words between two calls do not make the second call new.
    #[test]
    fn assistant_text_between_the_exchanges_keeps_the_repeat() {
        let history = vec![
            call("call-1", "read_file", json!({ "path": "a.rs" })),
            result("call-1", "{\"data\":\"same\"}"),
            LlmMessage::assistant_reasoning("still the same file"),
            LlmMessage::assistant("let me check again"),
        ];
        assert!(repeats_last_exchange(
            &history,
            "read_file",
            &json!({ "path": "a.rs" }),
            "{\"data\":\"same\"}"
        ));
    }

    /// Only a consecutive repeat is a duplicate: a different call in between
    /// makes the third exchange a fresh question.
    #[test]
    fn a_call_in_between_ends_the_run() {
        let history = vec![
            call("call-1", "read_file", json!({ "path": "a.rs" })),
            result("call-1", "{\"data\":\"same\"}"),
            call("call-2", "read_file", json!({ "path": "b.rs" })),
            result("call-2", "{\"data\":\"other\"}"),
        ];
        assert!(!repeats_last_exchange(
            &history,
            "read_file",
            &json!({ "path": "a.rs" }),
            "{\"data\":\"same\"}"
        ));
    }

    /// A new user turn asks again on purpose: its call is not a duplicate.
    #[test]
    fn a_user_turn_ends_the_run() {
        let history = vec![
            call("call-1", "read_file", json!({ "path": "a.rs" })),
            result("call-1", "{\"data\":\"same\"}"),
            LlmMessage::user_text("run it again"),
        ];
        assert!(!repeats_last_exchange(
            &history,
            "read_file",
            &json!({ "path": "a.rs" }),
            "{\"data\":\"same\"}"
        ));
    }
}

#[cfg(test)]
mod discovery_projection_tests {
    use super::{ReActEngine, compact_discovery_result, price_initial_tools};
    use crate::engine::SchemaBudget;
    use crate::llm::{LlmContext, LlmTool, ReactContext};
    use crate::runtime::NoopApp;
    use serde_json::json;

    fn definition() -> LlmTool {
        LlmTool::function(
            "lookup",
            "Find a record",
            json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }),
        )
    }

    fn result() -> serde_json::Value {
        let tool = definition();
        json!({"name": tool.name, "description": tool.description,
            "parameters": tool.parameters, "version": "1", "capability_id": "records.lookup"})
    }

    #[test]
    fn an_advertised_lookup_does_not_spend_or_duplicate_a_definition() {
        let mut context = LlmContext::default();
        context.add_tool(definition());
        let mut budget = SchemaBudget::new(4096, 1024);
        price_initial_tools(&mut budget, &context);
        let before = budget.spent();
        let reveal = ReActEngine::<NoopApp>::reveal_tools(&result(), &mut context, &mut budget);
        assert_eq!(reveal.revealed, 0);
        assert_eq!(reveal.rejected, 0);
        assert_eq!(context.tools().unwrap().len(), 1);
        assert_eq!(budget.spent(), before);
    }

    #[test]
    fn only_a_matching_live_schema_is_removed_from_the_model_view() {
        let original = result();
        let mut projected = original.clone();
        compact_discovery_result(&mut projected, None);
        assert_eq!(projected, original);
        let mut other = definition();
        other.parameters = json!({"type": "object"});
        compact_discovery_result(&mut projected, Some(&[other]));
        assert_eq!(projected, original);

        compact_discovery_result(&mut projected, Some(&[definition()]));
        assert!(projected.get("parameters").is_none());
        assert!(projected.get("description").is_none());
        assert_eq!(projected["name"], "lookup");
        assert_eq!(projected["schema_in_tools"], true);
        assert_eq!(projected["capability_id"], "records.lookup");
        assert!(original.get("parameters").is_some());
        let mut search = json!({"tools": [{"name": "lookup", "description": "Find a record"}]});
        let before = search.clone();
        compact_discovery_result(&mut search, Some(&[definition()]));
        assert_eq!(search, before);
    }

    #[test]
    fn a_new_lookup_is_compacted_after_reveal_but_a_refused_one_is_not() {
        let mut context = LlmContext::default();
        let mut budget = SchemaBudget::new(4096, 1024);
        let reveal = ReActEngine::<NoopApp>::reveal_tools(&result(), &mut context, &mut budget);
        assert_eq!(reveal.revealed, 1);
        let mut projected = result();
        compact_discovery_result(&mut projected, context.tools());
        assert!(projected.get("parameters").is_none());
        let mut empty = LlmContext::default();
        let mut tiny = SchemaBudget::new(1, 1);
        let refused = ReActEngine::<NoopApp>::reveal_tools(&result(), &mut empty, &mut tiny);
        assert_eq!(refused.rejected, 1);
        let mut unchanged = result();
        compact_discovery_result(&mut unchanged, empty.tools());
        assert!(unchanged.get("parameters").is_some());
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
