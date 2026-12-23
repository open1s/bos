//! Execution safety for one agent run.
//!
//! The layer gives a run a finite budget (model turns, tool calls, wall time),
//! records its lifecycle, correlates tool invocations, detects the common loop
//! shapes without another model, and drives a bounded recovery state machine.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the model is told when a loop was detected for the first time.
pub const LOOP_NUDGE_NOTE: &str = "Your recent steps are repeating without new information. Do not repeat the same call or answer: use the result already in the conversation, or take a different concrete step.";

/// What the model is told when the loop survived the nudge and is redirected.
pub const LOOP_REDIRECT_NOTE: &str = "The repeated step is now blocked for this turn. Choose a different tool or different arguments, or answer in plain text with what is established and what is blocked.";

/// What the model is told when no recovery remains and the run must close.
pub const LOOP_TERMINATE_NOTE: &str = "Recovery attempts are exhausted because the run kept looping. Stop calling tools and reply in plain text: state what is established, what is blocked, and what the reader should do next.";

/// What the model is told when its reply degenerated into repetition instead of
/// answering.
pub const DEGENERATE_NOTE: &str = "Your last reply repeated the same lines many times instead of answering. Write the answer once: no repeated sentences, no restating what you are about to do, no plan narration.";

/// What the model is told when a reply degenerated a second time.
pub const DEGENERATE_REDIRECT_NOTE: &str = "You repeated the same lines again. Nothing may be repeated now: give the answer itself, each point stated exactly once, or say plainly that you cannot.";

/// Shortest body worth testing for degeneration.
const DEGENERATE_MIN_CHARS: usize = 480;
/// Fewest prose segments a body must carry before its repetition means anything.
const DEGENERATE_MIN_SEGMENTS: usize = 10;
/// Letters and digits a segment needs to read as prose rather than as a rule,
/// a fence or a lone brace.
const DEGENERATE_MIN_ALNUM: usize = 3;
/// Distinct-to-total divisor: a body whose segments are two thirds repeats has
/// stopped saying anything new.
const DEGENERATE_DIVISOR: usize = 3;
/// Occurrences of one segment before its repetition counts as degeneration.
const DEGENERATE_MIN_REPEATS: usize = 3;
/// How much of the tail the detector reads.
const DEGENERATE_WINDOW_CHARS: usize = 16_000;

/// A deterministic 64-bit fingerprint of `text` (FNV-1a).
pub fn fingerprint_str(text: &str) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Collapse whitespace so two renderings of the same content fingerprint alike.
pub fn normalize_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(&map[*key]));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => other.to_string(),
    }
}

/// A fingerprint of one tool call: tool name plus canonical arguments.
pub fn call_fingerprint(tool: &str, args: &Value) -> u64 {
    fingerprint_str(&format!("{tool}:{}", canonical_json(args)))
}

/// A fingerprint of one tool result body, independent of whitespace noise.
pub fn result_fingerprint(result: &str) -> u64 {
    fingerprint_str(&normalize_text(result))
}

/// A fingerprint of one model response: its text and the calls it requested.
pub fn response_fingerprint(text: &str, calls: &[(String, Value)]) -> u64 {
    let mut material = normalize_text(text);
    for (name, args) in calls {
        material.push('\u{1f}');
        material.push_str(name);
        material.push('\u{1e}');
        material.push_str(&canonical_json(args));
    }
    fingerprint_str(&material)
}

/// How many times the average prose segment repeats itself, when `text` has
/// degenerated into a repetition loop. Returns `None` for prose that still says
/// something new.
///
/// A model that narrates instead of acting emits the same short lines over and
/// over ("Emitting the tool call." / "Here it is.") and never produces a tool
/// call, so no call-level loop shape ever fires. This catches that body by its
/// own shape: many segments, few distinct ones.
pub fn degenerate_repeats(text: &str) -> Option<usize> {
    if text.len() < DEGENERATE_MIN_CHARS {
        return None;
    }
    let segments = prose_segments(text);
    if segments.len() < DEGENERATE_MIN_SEGMENTS {
        return None;
    }
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for segment in &segments {
        *counts.entry(segment.as_str()).or_insert(0) += 1;
    }
    if counts.len() * DEGENERATE_DIVISOR > segments.len() {
        return None;
    }
    if counts.values().copied().max().unwrap_or(0) < DEGENERATE_MIN_REPEATS {
        return None;
    }
    Some(segments.len() / counts.len().max(1))
}

/// The normalized prose segments of the tail of `text`: lines and sentences
/// that carry words rather than punctuation, table rules or braces.
fn prose_segments(text: &str) -> Vec<String> {
    let mut start = text.len().saturating_sub(DEGENERATE_WINDOW_CHARS);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let window = &text[start..];
    let mut segments = Vec::new();
    let mut current = String::new();
    for ch in window.chars() {
        if matches!(
            ch,
            '\n' | '\r' | '.' | '!' | '?' | ';' | '。' | '！' | '？' | '；'
        ) {
            push_prose_segment(&mut segments, &mut current);
        } else {
            current.push(ch);
        }
    }
    push_prose_segment(&mut segments, &mut current);
    segments
}

fn push_prose_segment(segments: &mut Vec<String>, current: &mut String) {
    let alnum = current.chars().filter(|ch| ch.is_alphanumeric()).count();
    if alnum >= DEGENERATE_MIN_ALNUM {
        segments.push(normalize_text(current).to_lowercase());
    }
    current.clear();
}

/// A budget limit that ended a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BudgetLimit {
    /// The wall-clock budget elapsed.
    WallTime,
    /// The logical model-turn budget was exhausted.
    ModelTurns,
    /// The tool-call budget was exhausted.
    ToolCalls,
    /// The recovery-attempt budget was exhausted.
    RecoveryAttempts,
}

impl fmt::Display for BudgetLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::WallTime => "wall-clock time",
            Self::ModelTurns => "model turns",
            Self::ToolCalls => "tool calls",
            Self::RecoveryAttempts => "recovery attempts",
        };
        f.write_str(label)
    }
}

/// Finite limits for one agent run. Zero means no limit for that dimension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionBudget {
    /// Logical model turns (one request/response round) allowed in a run.
    pub max_model_turns: usize,
    /// Tool invocations allowed in a run.
    pub max_tool_calls: usize,
    /// Wall-clock time allowed for a run.
    #[serde(with = "duration_millis")]
    pub max_wall_time: Duration,
    /// Recovery attempts allowed before a looping run is terminated.
    pub max_recovery_attempts: usize,
    /// Identical consecutive responses or exchanges that count as a loop.
    pub loop_repeat_limit: usize,
    /// Steps without a new result fingerprint that count as stagnation.
    pub stagnation_limit: usize,
}

impl Default for ExecutionBudget {
    fn default() -> Self {
        Self {
            max_model_turns: 64,
            max_tool_calls: 256,
            max_wall_time: Duration::from_secs(30 * 60),
            max_recovery_attempts: 3,
            loop_repeat_limit: 3,
            stagnation_limit: 8,
        }
    }
}

impl ExecutionBudget {
    /// A budget with no finite limits. Callers opt in explicitly.
    pub fn unlimited() -> Self {
        Self {
            max_model_turns: 0,
            max_tool_calls: 0,
            max_wall_time: Duration::ZERO,
            max_recovery_attempts: 0,
            loop_repeat_limit: 3,
            stagnation_limit: 8,
        }
    }

    /// Set the logical model-turn limit.
    pub fn with_model_turns(mut self, turns: usize) -> Self {
        self.max_model_turns = turns;
        self
    }

    /// Set the tool-call limit.
    pub fn with_tool_calls(mut self, calls: usize) -> Self {
        self.max_tool_calls = calls;
        self
    }

    /// Set the wall-clock limit.
    pub fn with_wall_time(mut self, limit: Duration) -> Self {
        self.max_wall_time = limit;
        self
    }

    /// Set the recovery-attempt limit.
    pub fn with_recovery_attempts(mut self, attempts: usize) -> Self {
        self.max_recovery_attempts = attempts;
        self
    }
}

mod duration_millis {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(value: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(value.as_millis() as u64)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        Ok(Duration::from_millis(u64::deserialize(d)?))
    }
}

/// Lifecycle phase of one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunPhase {
    /// Created but not started.
    Pending,
    /// Executing normally.
    Running,
    /// A loop was detected and recovery is in progress.
    Recovering,
    /// The model finished the run.
    Completed,
    /// The run was cancelled from outside.
    Cancelled,
    /// A finite budget ended the run.
    Exhausted,
    /// The run ended with an error.
    Failed,
}

/// Why a run ended, when it did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminationReason {
    /// The run finished normally.
    Completed,
    /// The run was cancelled.
    Cancelled,
    /// A finite budget ended the run.
    Budget(BudgetLimit),
    /// Loop recovery was exhausted.
    Loop(LoopKind),
}

/// Kind of loop the detector recognized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LoopKind {
    /// The same model response repeated consecutively.
    RepeatedResponse,
    /// The same tool call repeated consecutively.
    RepeatedToolCall,
    /// The same call and result exchange repeated.
    RepeatedExchange,
    /// Two states alternated (A, B, A, B).
    Oscillation,
    /// Steps ran without producing a new result.
    Stagnation,
    /// A delegation edge closed a cycle in the agent graph.
    DelegationCycle,
    /// One reply repeated its own lines instead of answering.
    Degenerate,
}

impl fmt::Display for LoopSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.tool {
            Some(tool) => write!(f, "{} via {tool} ({} repeats)", self.kind, self.repeats),
            None => write!(f, "{} ({} repeats)", self.kind, self.repeats),
        }
    }
}

impl fmt::Display for LoopKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::RepeatedResponse => "repeated response",
            Self::RepeatedToolCall => "repeated tool call",
            Self::RepeatedExchange => "repeated tool exchange",
            Self::Oscillation => "oscillation",
            Self::Stagnation => "stagnation",
            Self::DelegationCycle => "delegation cycle",
            Self::Degenerate => "degenerate repetition",
        };
        f.write_str(label)
    }
}

/// One detected loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopSignal {
    /// Which loop was recognized.
    pub kind: LoopKind,
    /// How many times the loop shape has repeated.
    pub repeats: usize,
    /// Fingerprint of the looping item.
    pub fingerprint: u64,
    /// Tool involved, when the loop is about a tool.
    pub tool: Option<String>,
}

/// Progress and loop detector over model responses and tool exchanges.
#[derive(Debug, Clone)]
pub struct LoopDetector {
    repeat_limit: usize,
    stagnation_limit: usize,
    last_response: Option<u64>,
    response_streak: usize,
    response_history: VecDeque<u64>,
    call_history: VecDeque<u64>,
    call_counts: HashMap<u64, usize>,
    exchange_counts: HashMap<(u64, u64), usize>,
    seen_results: HashSet<u64>,
    steps_since_progress: usize,
}

impl LoopDetector {
    /// Create a detector using the thresholds of `budget`.
    pub fn new(budget: &ExecutionBudget) -> Self {
        Self {
            repeat_limit: budget.loop_repeat_limit.max(2),
            stagnation_limit: budget.stagnation_limit.max(2),
            last_response: None,
            response_streak: 0,
            response_history: VecDeque::with_capacity(8),
            call_history: VecDeque::with_capacity(16),
            call_counts: HashMap::new(),
            exchange_counts: HashMap::new(),
            seen_results: HashSet::new(),
            steps_since_progress: 0,
        }
    }

    /// Number of tool exchanges since the last new result fingerprint.
    pub fn steps_since_progress(&self) -> usize {
        self.steps_since_progress
    }

    /// Whether a result fingerprint was observed before.
    pub fn is_new_result(&self, result_fp: u64) -> bool {
        !self.seen_results.contains(&result_fp)
    }

    /// Observe one model response. Returns a signal when it completes a loop.
    pub fn observe_response(
        &mut self,
        text: &str,
        calls: &[(String, Value)],
    ) -> Option<LoopSignal> {
        if text.trim().is_empty() && calls.is_empty() {
            return None;
        }
        let fp = response_fingerprint(text, calls);
        if self.last_response == Some(fp) {
            self.response_streak += 1;
        } else {
            self.last_response = Some(fp);
            self.response_streak = 1;
        }
        self.response_history.push_back(fp);
        if self.response_history.len() > 8 {
            self.response_history.pop_front();
        }
        if let Some(repeats) = degenerate_repeats(text) {
            return Some(LoopSignal {
                kind: LoopKind::Degenerate,
                repeats,
                fingerprint: fp,
                tool: None,
            });
        }
        if let Some(signal) = self.oscillation(
            &self
                .response_history
                .clone()
                .into_iter()
                .collect::<Vec<_>>(),
            LoopKind::RepeatedResponse,
            None,
        ) {
            return Some(signal);
        }
        if self.response_streak >= self.repeat_limit {
            return Some(LoopSignal {
                kind: LoopKind::RepeatedResponse,
                repeats: self.response_streak,
                fingerprint: fp,
                tool: None,
            });
        }
        None
    }

    /// Observe one finished tool exchange. Returns a signal when it loops.
    pub fn observe_exchange(
        &mut self,
        tool: &str,
        call_fp: u64,
        result_fp: u64,
    ) -> Option<LoopSignal> {
        let exchange = (call_fp, result_fp);
        let exchange_count = {
            let count = self.exchange_counts.entry(exchange).or_insert(0);
            *count += 1;
            *count
        };
        let call_count = {
            let count = self.call_counts.entry(call_fp).or_insert(0);
            *count += 1;
            *count
        };
        self.call_history.push_back(call_fp);
        if self.call_history.len() > 16 {
            self.call_history.pop_front();
        }
        if self.seen_results.insert(result_fp) {
            self.steps_since_progress = 0;
        } else {
            self.steps_since_progress += 1;
        }

        if exchange_count >= self.repeat_limit {
            return Some(LoopSignal {
                kind: LoopKind::RepeatedExchange,
                repeats: exchange_count,
                fingerprint: call_fp,
                tool: Some(tool.to_string()),
            });
        }
        if call_count >= self.repeat_limit {
            return Some(LoopSignal {
                kind: LoopKind::RepeatedToolCall,
                repeats: call_count,
                fingerprint: call_fp,
                tool: Some(tool.to_string()),
            });
        }
        let history: Vec<u64> = self.call_history.iter().copied().collect();
        if let Some(signal) = self.oscillation(&history, LoopKind::Oscillation, Some(tool)) {
            return Some(signal);
        }
        if self.steps_since_progress >= self.stagnation_limit {
            return Some(LoopSignal {
                kind: LoopKind::Stagnation,
                repeats: self.steps_since_progress,
                fingerprint: result_fp,
                tool: Some(tool.to_string()),
            });
        }
        None
    }

    /// True when the exchange count for one call/result pair crossed the limit.
    pub fn exchange_count(&self, call_fp: u64, result_fp: u64) -> usize {
        self.exchange_counts
            .get(&(call_fp, result_fp))
            .copied()
            .unwrap_or(0)
    }

    fn oscillation(
        &self,
        history: &[u64],
        kind: LoopKind,
        tool: Option<&str>,
    ) -> Option<LoopSignal> {
        if history.len() < 4 {
            return None;
        }
        let tail = &history[history.len() - 4..];
        if tail[0] == tail[2] && tail[1] == tail[3] && tail[0] != tail[1] {
            return Some(LoopSignal {
                kind,
                repeats: 2,
                fingerprint: tail[0],
                tool: tool.map(str::to_string),
            });
        }
        None
    }
}

/// Tracks delegation edges and detects a cycle before it can recurse forever.
#[derive(Debug, Clone, Default)]
pub struct DelegationTracker {
    edges: HashMap<String, Vec<String>>,
    reported: HashSet<(String, String)>,
}

impl DelegationTracker {
    /// Record a delegation from `parent` to `child`; a signal means `child`
    /// already reaches `parent`, closing a cycle.
    pub fn observe(&mut self, parent: &str, child: &str) -> Option<LoopSignal> {
        let edge = (parent.to_string(), child.to_string());
        let cyclic = parent == child || self.reaches(child, parent);
        if !self
            .edges
            .entry(parent.to_string())
            .or_default()
            .iter()
            .any(|known| known == child)
        {
            self.edges
                .entry(parent.to_string())
                .or_default()
                .push(child.to_string());
        }
        if cyclic && self.reported.insert(edge) {
            return Some(LoopSignal {
                kind: LoopKind::DelegationCycle,
                repeats: 1,
                fingerprint: fingerprint_str(&format!("{parent}->{child}")),
                tool: None,
            });
        }
        None
    }

    /// Whether `to` is reachable from `from` through recorded edges.
    pub fn reaches(&self, from: &str, to: &str) -> bool {
        if from == to {
            return true;
        }
        let mut stack = vec![from];
        let mut seen: HashSet<&str> = HashSet::new();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            let Some(next) = self.edges.get(node) else {
                continue;
            };
            for child in next {
                if child == to {
                    return true;
                }
                stack.push(child);
            }
        }
        false
    }
}

/// What the engine should do after a loop signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Nothing to do.
    Continue,
    /// Ask the model to change course before any tool is blocked.
    Nudge {
        /// Guidance text for the model.
        note: &'static str,
    },
    /// Block the repeated call and ask for another strategy.
    Redirect {
        /// Guidance text for the model.
        note: &'static str,
        /// The repeated call blocked for the rest of the run.
        blocked_call: u64,
        /// Tool that the blocked call names.
        tool: Option<String>,
    },
    /// Close the run because no recovery remains.
    Terminate {
        /// Guidance text for the model.
        note: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum RecoveryStage {
    Observe,
    Nudged,
    Redirected,
    Terminated,
}

/// Bounded recovery state machine for loop signals.
#[derive(Debug, Clone)]
pub struct RecoveryState {
    stage: RecoveryStage,
    attempts: usize,
    total_attempts: usize,
    max_attempts: usize,
    blocked_calls: HashMap<u64, String>,
    last_signal: Option<LoopKind>,
}

impl RecoveryState {
    /// Create a recovery state bounded by `budget.max_recovery_attempts`.
    pub fn new(budget: &ExecutionBudget) -> Self {
        Self {
            stage: RecoveryStage::Observe,
            attempts: 0,
            total_attempts: 0,
            max_attempts: budget.max_recovery_attempts,
            blocked_calls: HashMap::new(),
            last_signal: None,
        }
    }

    /// Total recovery attempts spent.
    pub fn total_attempts(&self) -> usize {
        self.total_attempts
    }

    /// Decide the next recovery step for `signal`.
    pub fn decide(&mut self, signal: &LoopSignal) -> RecoveryAction {
        if self.stage == RecoveryStage::Terminated {
            return RecoveryAction::Terminate {
                note: LOOP_TERMINATE_NOTE,
            };
        }
        if self.max_attempts > 0 && self.total_attempts >= self.max_attempts {
            self.stage = RecoveryStage::Terminated;
            return RecoveryAction::Terminate {
                note: LOOP_TERMINATE_NOTE,
            };
        }
        // A different loop kind inside the same failing run does not earn a
        // fresh escalation: alternating signals still spend one recovery budget.
        self.last_signal = Some(signal.kind);
        // A reply that repeated itself has no call to block, only words to
        // replace, so it is told what to stop doing instead.
        let degenerate = signal.kind == LoopKind::Degenerate;
        self.attempts += 1;
        self.total_attempts += 1;
        match self.stage {
            RecoveryStage::Observe | RecoveryStage::Nudged => {
                self.stage = RecoveryStage::Redirected;
                RecoveryAction::Nudge {
                    note: if degenerate {
                        DEGENERATE_NOTE
                    } else {
                        LOOP_NUDGE_NOTE
                    },
                }
            }
            RecoveryStage::Redirected => {
                self.stage = RecoveryStage::Redirected;
                if !degenerate {
                    self.blocked_calls
                        .insert(signal.fingerprint, signal.tool.clone().unwrap_or_default());
                }
                RecoveryAction::Redirect {
                    note: if degenerate {
                        DEGENERATE_REDIRECT_NOTE
                    } else {
                        LOOP_REDIRECT_NOTE
                    },
                    blocked_call: signal.fingerprint,
                    tool: signal.tool.clone(),
                }
            }
            RecoveryStage::Terminated => RecoveryAction::Terminate {
                note: LOOP_TERMINATE_NOTE,
            },
        }
    }

    /// Note real progress and de-escalate the current recovery stage.
    pub fn note_progress(&mut self) {
        self.stage = RecoveryStage::Observe;
        self.attempts = 0;
        self.last_signal = None;
    }

    /// Whether the repeated call is blocked for the rest of the run.
    pub fn is_blocked(&self, call_fp: u64) -> bool {
        self.blocked_calls.contains_key(&call_fp)
    }

    /// The synthetic model-facing result for a blocked call.
    pub fn blocked_reason(&self, tool: &str) -> String {
        format!(
            "{{\"tool\":\"{tool}\",\"error\":\"blocked_repeat\",\"message\":\"This exact call was blocked after it looped; choose different arguments, another tool, or answer in plain text.\"}}"
        )
    }
}

/// One correlated tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCorrelation {
    /// The id the model and hooks saw.
    pub call_id: String,
    /// The tool that ran.
    pub tool: String,
    /// Logical model turn (1-based) that requested the call.
    pub turn: usize,
    /// Fingerprint of the arguments.
    pub call_fp: u64,
    /// Fingerprint of the result, once it finished.
    pub result_fp: Option<u64>,
    /// Whether the call completed without error.
    pub ok: Option<bool>,
    /// Whether the call was skipped instead of executed.
    pub skipped: bool,
}

/// Decision for one tool invocation before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolDecision {
    /// Execute the tool.
    Run,
    /// Skip the tool and return the synthetic reason.
    Skipped {
        /// Model-facing reason.
        reason: String,
    },
}

/// A live run's accounting, loop detection, recovery and correlations.
pub struct RunSafety {
    budget: ExecutionBudget,
    phase: RunPhase,
    termination: Option<TerminationReason>,
    started_at: Instant,
    model_turns: usize,
    tool_calls: usize,
    detector: LoopDetector,
    recovery: RecoveryState,
    delegations: DelegationTracker,
    correlations: Vec<ToolCorrelation>,
    open_calls: HashMap<String, usize>,
    signals: Vec<LoopSignal>,
    slot: Option<Arc<Mutex<Option<RunDiagnostics>>>>,
}

impl RunSafety {
    /// Create run safety for `budget`.
    pub fn new(budget: ExecutionBudget) -> Self {
        let detector = LoopDetector::new(&budget);
        let recovery = RecoveryState::new(&budget);
        Self {
            budget,
            phase: RunPhase::Pending,
            termination: None,
            started_at: Instant::now(),
            model_turns: 0,
            tool_calls: 0,
            detector,
            recovery,
            delegations: DelegationTracker::default(),
            correlations: Vec::new(),
            open_calls: HashMap::new(),
            signals: Vec::new(),
            slot: None,
        }
    }

    /// Publish diagnostics to `slot` after every notable event.
    pub fn attach(mut self, slot: Arc<Mutex<Option<RunDiagnostics>>>) -> Self {
        self.slot = Some(slot);
        self
    }

    /// The current lifecycle phase.
    pub fn phase(&self) -> RunPhase {
        self.phase
    }

    /// The reason the run ended, when it did.
    pub fn termination(&self) -> Option<&TerminationReason> {
        self.termination.as_ref()
    }

    /// Start the run.
    pub fn start(&mut self) {
        self.phase = RunPhase::Running;
        self.started_at = Instant::now();
        self.publish();
    }

    /// Logical model turns accounted so far.
    pub fn model_turns(&self) -> usize {
        self.model_turns
    }

    /// Tool calls accounted so far.
    pub fn tool_calls(&self) -> usize {
        self.tool_calls
    }

    /// Check the wall-clock budget.
    pub fn check_deadline(&mut self) -> Result<(), BudgetLimit> {
        if self.budget.max_wall_time.is_zero() {
            return Ok(());
        }
        if self.started_at.elapsed() < self.budget.max_wall_time {
            return Ok(());
        }
        self.termination = Some(TerminationReason::Budget(BudgetLimit::WallTime));
        self.phase = RunPhase::Exhausted;
        self.publish();
        Err(BudgetLimit::WallTime)
    }

    /// Account one logical model turn before it is requested.
    pub fn begin_model_turn(&mut self) -> Result<usize, BudgetLimit> {
        self.check_deadline()?;
        if self.budget.max_model_turns > 0 && self.model_turns >= self.budget.max_model_turns {
            self.termination = Some(TerminationReason::Budget(BudgetLimit::ModelTurns));
            self.phase = RunPhase::Exhausted;
            self.publish();
            return Err(BudgetLimit::ModelTurns);
        }
        self.model_turns += 1;
        self.phase = RunPhase::Running;
        self.publish();
        Ok(self.model_turns)
    }

    /// Account and gate one tool invocation before it executes.
    pub fn begin_tool_call(
        &mut self,
        call_id: &str,
        tool: &str,
        args: &Value,
    ) -> Result<ToolDecision, BudgetLimit> {
        self.check_deadline()?;
        if self.budget.max_tool_calls > 0 && self.tool_calls >= self.budget.max_tool_calls {
            self.termination = Some(TerminationReason::Budget(BudgetLimit::ToolCalls));
            self.phase = RunPhase::Exhausted;
            self.publish();
            return Err(BudgetLimit::ToolCalls);
        }
        self.tool_calls += 1;
        let call_fp = call_fingerprint(tool, args);
        let blocked = self.recovery.is_blocked(call_fp);
        let index = self.correlations.len();
        self.correlations.push(ToolCorrelation {
            call_id: call_id.to_string(),
            tool: tool.to_string(),
            turn: self.model_turns,
            call_fp,
            result_fp: None,
            ok: None,
            skipped: blocked,
        });
        self.open_calls.insert(call_id.to_string(), index);
        self.publish();
        if blocked {
            return Ok(ToolDecision::Skipped {
                reason: self.recovery.blocked_reason(tool),
            });
        }
        Ok(ToolDecision::Run)
    }

    /// Close the correlation for `call_id` with its result, returning a loop
    /// signal the caller feeds to [`Self::recover`].
    pub fn finish_tool_call(
        &mut self,
        call_id: &str,
        result: &str,
        ok: bool,
    ) -> Option<LoopSignal> {
        let index = self.open_calls.remove(call_id)?;
        let result_fp = result_fingerprint(result);
        let tool = self.correlations[index].tool.clone();
        let call_fp = self.correlations[index].call_fp;
        self.correlations[index].result_fp = Some(result_fp);
        self.correlations[index].ok = Some(ok);
        if self.detector.is_new_result(result_fp) {
            self.recovery.note_progress();
        }
        let signal = self.detector.observe_exchange(&tool, call_fp, result_fp);
        self.publish();
        signal
    }

    /// Observe one model response and recover when it completes a loop.
    /// Returns the signal and the action the caller must apply.
    pub fn observe_model_response(
        &mut self,
        text: &str,
        calls: &[(String, Value)],
    ) -> Option<(LoopSignal, RecoveryAction)> {
        let signal = self.detector.observe_response(text, calls)?;
        self.signals.push(signal.clone());
        self.phase = RunPhase::Recovering;
        let action = self.recovery.decide(&signal);
        self.publish();
        Some((signal, action))
    }

    /// Feed a loop signal directly to recovery.
    pub fn recover(&mut self, signal: &LoopSignal) -> RecoveryAction {
        self.signals.push(signal.clone());
        self.phase = RunPhase::Recovering;
        let action = self.recovery.decide(signal);
        self.publish();
        action
    }

    /// Record a delegation edge and report a cycle.
    pub fn observe_delegation(&mut self, parent: &str, child: &str) -> Option<LoopSignal> {
        let signal = self.delegations.observe(parent, child)?;
        self.signals.push(signal.clone());
        self.publish();
        Some(signal)
    }

    /// Total recovery attempts spent.
    pub fn recovery_attempts(&self) -> usize {
        self.recovery.total_attempts()
    }

    /// Steps since the last new result fingerprint.
    pub fn steps_since_progress(&self) -> usize {
        self.detector.steps_since_progress()
    }

    /// Cancel the run; the caller must stop executing after this call.
    pub fn cancel(&mut self) {
        self.phase = RunPhase::Cancelled;
        self.termination = Some(TerminationReason::Cancelled);
        self.publish();
    }

    /// Mark the run completed. A run that already ended another way keeps the
    /// reason it ended: finishing the loop does not undo a termination.
    pub fn complete(&mut self) {
        if matches!(
            self.phase,
            RunPhase::Exhausted | RunPhase::Cancelled | RunPhase::Failed
        ) {
            return;
        }
        self.phase = RunPhase::Completed;
        self.termination = Some(TerminationReason::Completed);
        self.publish();
    }

    /// Mark the run failed.
    pub fn fail(&mut self) {
        if matches!(
            self.phase,
            RunPhase::Completed | RunPhase::Cancelled | RunPhase::Exhausted
        ) {
            return;
        }
        self.phase = RunPhase::Failed;
        self.publish();
    }

    /// Mark the run terminated by a loop after recovery ran out.
    pub fn terminate_loop(&mut self, kind: LoopKind) {
        self.phase = RunPhase::Exhausted;
        self.termination = Some(TerminationReason::Loop(kind));
        self.publish();
    }

    /// Mark the run terminated by a budget limit.
    pub fn terminate_budget(&mut self, limit: BudgetLimit) {
        self.phase = RunPhase::Exhausted;
        self.termination = Some(TerminationReason::Budget(limit));
        self.publish();
    }

    /// A serializable snapshot for trajectory diagnostics and UI surfaces.
    pub fn diagnostics(&self) -> RunDiagnostics {
        RunDiagnostics {
            phase: self.phase,
            termination: self.termination.clone(),
            model_turns: self.model_turns,
            tool_calls: self.tool_calls,
            recovery_attempts: self.recovery.total_attempts(),
            steps_since_progress: self.detector.steps_since_progress(),
            loops: self.signals.clone(),
            tools: self.correlations.clone(),
        }
    }

    fn publish(&self) {
        if let Some(slot) = &self.slot
            && let Ok(mut guard) = slot.lock()
        {
            *guard = Some(self.diagnostics());
        }
    }
}

/// Serializable diagnostics of one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDiagnostics {
    /// Final or current lifecycle phase.
    pub phase: RunPhase,
    /// Why the run ended, when it did.
    pub termination: Option<TerminationReason>,
    /// Logical model turns accounted.
    pub model_turns: usize,
    /// Tool calls accounted.
    pub tool_calls: usize,
    /// Recovery attempts spent.
    pub recovery_attempts: usize,
    /// Steps since the last new result fingerprint.
    pub steps_since_progress: usize,
    /// Loop signals observed, in order.
    pub loops: Vec<LoopSignal>,
    /// Correlated tool invocations, in order.
    pub tools: Vec<ToolCorrelation>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_budget_is_finite() {
        let budget = ExecutionBudget::default();
        assert!(budget.max_model_turns > 0);
        assert!(budget.max_tool_calls > 0);
        assert!(!budget.max_wall_time.is_zero());
        assert!(budget.max_recovery_attempts > 0);
    }

    #[test]
    fn call_fingerprint_ignores_object_key_order() {
        let a = serde_json::json!({ "a": 1, "b": { "x": true, "y": 2 } });
        let b = serde_json::json!({ "b": { "y": 2, "x": true }, "a": 1 });
        assert_eq!(call_fingerprint("read", &a), call_fingerprint("read", &b));
        assert_ne!(call_fingerprint("read", &a), call_fingerprint("write", &a));
    }

    #[test]
    fn repeated_response_is_detected() {
        let mut detector = LoopDetector::new(&ExecutionBudget::default());
        let calls = vec![("read".to_string(), serde_json::json!({ "path": "a" }))];
        assert!(detector.observe_response("same", &calls).is_none());
        assert!(detector.observe_response("same", &calls).is_none());
        let signal = detector
            .observe_response(" same ", &calls)
            .expect("third identical response loops");
        assert_eq!(signal.kind, LoopKind::RepeatedResponse);
    }

    #[test]
    fn repeated_exchange_is_detected() {
        let mut detector = LoopDetector::new(&ExecutionBudget::default());
        let call = call_fingerprint("read", &serde_json::json!({ "path": "a" }));
        let result = result_fingerprint("steady");
        assert!(detector.observe_exchange("read", call, result).is_none());
        assert!(detector.observe_exchange("read", call, result).is_none());
        let signal = detector
            .observe_exchange("read", call, result)
            .expect("third identical exchange loops");
        assert_eq!(signal.kind, LoopKind::RepeatedExchange);
        assert_eq!(signal.tool.as_deref(), Some("read"));
    }

    #[test]
    fn oscillation_is_detected() {
        let mut detector = LoopDetector::new(&ExecutionBudget::default());
        let a = call_fingerprint("read", &serde_json::json!({ "path": "a" }));
        let b = call_fingerprint("read", &serde_json::json!({ "path": "b" }));
        assert!(detector.observe_exchange("read", a, 1).is_none());
        assert!(detector.observe_exchange("read", b, 2).is_none());
        assert!(detector.observe_exchange("read", a, 1).is_none());
        let signal = detector
            .observe_exchange("read", b, 2)
            .expect("A B A B loops");
        assert_eq!(signal.kind, LoopKind::Oscillation);
    }

    #[test]
    fn stagnation_is_detected_without_new_results() {
        let budget = ExecutionBudget {
            stagnation_limit: 3,
            ..Default::default()
        };
        let mut detector = LoopDetector::new(&budget);
        assert!(detector.observe_exchange("read", 1, 10).is_none());
        assert!(detector.observe_exchange("read", 2, 10).is_none());
        assert!(detector.observe_exchange("read", 3, 10).is_none());
        let signal = detector
            .observe_exchange("read", 4, 10)
            .expect("no new result");
        assert_eq!(signal.kind, LoopKind::Stagnation);
    }

    #[test]
    fn delegation_cycle_is_detected() {
        let mut tracker = DelegationTracker::default();
        assert!(tracker.observe("a", "b").is_none());
        assert!(tracker.observe("b", "c").is_none());
        let signal = tracker.observe("c", "a").expect("c -> a closes the cycle");
        assert_eq!(signal.kind, LoopKind::DelegationCycle);
    }

    #[test]
    fn recovery_escalates_and_terminates() {
        let budget = ExecutionBudget {
            max_recovery_attempts: 3,
            ..Default::default()
        };
        let mut recovery = RecoveryState::new(&budget);
        let signal = LoopSignal {
            kind: LoopKind::RepeatedExchange,
            repeats: 3,
            fingerprint: 42,
            tool: Some("read".to_string()),
        };
        assert!(matches!(
            recovery.decide(&signal),
            RecoveryAction::Nudge { .. }
        ));
        let action = recovery.decide(&signal);
        assert!(matches!(
            action,
            RecoveryAction::Redirect {
                blocked_call: 42,
                ..
            }
        ));
        assert!(recovery.is_blocked(42));
        let third = recovery.decide(&signal);
        assert!(matches!(third, RecoveryAction::Redirect { .. }));
        let fourth = recovery.decide(&signal);
        assert!(matches!(fourth, RecoveryAction::Terminate { .. }));
    }

    #[test]
    fn budget_accounting_stops_over_limit() {
        let mut safety = RunSafety::new(
            ExecutionBudget::default()
                .with_model_turns(2)
                .with_tool_calls(1),
        );
        safety.start();
        assert_eq!(safety.begin_model_turn(), Ok(1));
        assert_eq!(safety.begin_model_turn(), Ok(2));
        assert_eq!(safety.begin_model_turn(), Err(BudgetLimit::ModelTurns));
        assert_eq!(safety.phase(), RunPhase::Exhausted);

        let mut safety = RunSafety::new(ExecutionBudget::default().with_tool_calls(1));
        safety.start();
        let args = serde_json::json!({});
        assert_eq!(
            safety.begin_tool_call("c1", "read", &args),
            Ok(ToolDecision::Run)
        );
        assert_eq!(
            safety.begin_tool_call("c2", "read", &args),
            Err(BudgetLimit::ToolCalls)
        );
    }

    #[test]
    fn wall_time_budget_stops_over_limit() {
        let budget = ExecutionBudget {
            max_wall_time: Duration::from_nanos(1),
            ..Default::default()
        };
        let mut safety = RunSafety::new(budget);
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(safety.check_deadline(), Err(BudgetLimit::WallTime));
        assert_eq!(safety.phase(), RunPhase::Exhausted);
    }

    #[test]
    fn blocked_call_is_skipped_without_running() {
        let mut safety = RunSafety::new(ExecutionBudget::default());
        safety.start();
        let args = serde_json::json!({ "path": "a" });
        let call = call_fingerprint("read", &args);
        safety
            .recovery
            .blocked_calls
            .insert(call, "read".to_string());
        assert_eq!(
            safety.begin_tool_call("c1", "read", &args),
            Ok(ToolDecision::Skipped {
                reason: safety.recovery.blocked_reason("read")
            })
        );
        let diagnostics = safety.diagnostics();
        assert!(diagnostics.tools[0].skipped);
    }

    #[test]
    fn tool_invocation_correlation_tracks_result() {
        let mut safety = RunSafety::new(ExecutionBudget::default());
        safety.start();
        let args = serde_json::json!({ "path": "a" });
        safety
            .begin_tool_call("call-1", "read", &args)
            .expect("within budget");
        let _ = safety.finish_tool_call("call-1", "ok", true);
        let diagnostics = safety.diagnostics();
        assert_eq!(diagnostics.model_turns, 0);
        assert_eq!(diagnostics.tool_calls, 1);
        let correlation = &diagnostics.tools[0];
        assert_eq!(correlation.call_id, "call-1");
        assert_eq!(correlation.result_fp, Some(result_fingerprint("ok")));
        assert_eq!(correlation.ok, Some(true));
    }

    #[test]
    fn cancellation_is_recorded() {
        let mut safety = RunSafety::new(ExecutionBudget::default());
        safety.start();
        safety.cancel();
        assert_eq!(safety.phase(), RunPhase::Cancelled);
        assert_eq!(safety.termination(), Some(&TerminationReason::Cancelled));
    }

    /// The narration loop of one reply: many lines, a handful of distinct ones.
    fn narration_loop() -> String {
        let mut text = String::new();
        for _ in 0..20 {
            text.push_str("Here it is.\n");
            text.push_str("OK, emitting the tool call.\n");
            text.push_str("I'm calling the bash tool.\n");
            text.push_str("The command: grep for isEmptyAssistantMessage.\n");
            text.push_str("Emitting.\n");
        }
        text
    }

    #[test]
    fn a_reply_that_repeats_itself_is_degenerate() {
        let text = narration_loop();
        assert!(
            degenerate_repeats(&text).is_some_and(|repeats| repeats >= 3),
            "a narration loop is recognised"
        );
    }

    #[test]
    fn an_ordinary_answer_is_not_degenerate() {
        let text = "The build failed on the wire format test, because the vendor \
            body still carried max_tokens alongside max_completion_tokens. Both \
            spellings are now folded into one field.\n\n\
            Two things are left. The README still documents the old field, and \
            the vendor test asserts it. Each is a one-line fix.\n\n\
            Ask me to make those edits and I will.\n";
        assert_eq!(degenerate_repeats(text), None, "fresh prose is not a loop");
    }

    #[test]
    fn a_markdown_table_is_not_degenerate() {
        let mut text = String::from("| file | lines |\n| --- | --- |\n");
        for index in 0..40 {
            text.push_str(&format!(
                "| src/module_{index}.rs | {index} |\n| --- | --- |\n"
            ));
        }
        assert_eq!(
            degenerate_repeats(&text),
            None,
            "a table repeats its rules, not its content"
        );
    }

    #[test]
    fn a_degenerate_response_signals_its_own_kind() {
        let mut safety = RunSafety::new(ExecutionBudget::default());
        safety.start();
        let (signal, action) = safety
            .observe_model_response(&narration_loop(), &[])
            .expect("the narration loop is a loop signal");
        assert_eq!(signal.kind, LoopKind::Degenerate);
        assert!(
            matches!(action, RecoveryAction::Nudge { note } if note == DEGENERATE_NOTE),
            "the model is told to stop repeating itself: {action:?}"
        );
        assert_eq!(safety.diagnostics().loops[0].kind, LoopKind::Degenerate);
    }

    #[test]
    fn a_terminated_run_is_not_marked_completed() {
        let mut safety = RunSafety::new(ExecutionBudget::default());
        safety.start();
        safety.terminate_loop(LoopKind::Degenerate);
        safety.complete();
        assert_eq!(safety.phase(), RunPhase::Exhausted);
        assert_eq!(
            safety.termination(),
            Some(&TerminationReason::Loop(LoopKind::Degenerate))
        );
    }
}
