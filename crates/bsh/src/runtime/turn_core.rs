//! One turn's streaming execution, shared by the window runner and the Host.
//!
//! The window ([crate::runner::Runner]) and the standalone Host
//! ([super::agent_exec::AgentExecutor]) used to carry two copies of the same
//! loop: auto-compaction, context preparation, streaming, tool pairing, usage
//! accumulation, steering withdrawal and the action contract. The copies had
//! already drifted in small ways (parts, first-output stamping), and a third
//! interface would have made the drift permanent.
//!
//! [run_turn] is that one loop. It owns the model/tool work of exactly one turn
//! and reports what happened through two typed results:
//!
//! - the facts an interface draws as they arrive, through [TurnObserver];
//! - the structured [TurnOutcome] the interface persists or maps onto its own
//!   transcript schema when the turn ends.
//!
//! Everything an interface owns stays with it: the window keeps journaling the
//! transcript and captures memory; the Host keeps approvals, the review
//! snapshot, goal settlement and Store writes. The loop touches neither.

use std::sync::atomic::{AtomicBool, Ordering};

use agent::{Agent, StreamToken};
use futures::StreamExt;
use react::llm::{ActionIntent, Content};

use crate::model::{ContextInjection, TurnPart};
use crate::runtime::contract::TurnUsage;
use crate::runtime::executor::AutoCompaction;

/// Whether one streamed tool result reports a failure.
///
/// The window classifies a result for its action-contract status row; the
/// engine's envelope is the shared vocabulary. A transcript written before the
/// envelope is still recognized by its legacy `Error: ` prefix or a
/// payload-level `"success":false`.
pub(crate) fn tool_result_failed(output: &str) -> bool {
    react::tool::ToolResult::text_is_error(output)
}

/// How a turn's stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TurnTerminal {
    /// The provider finished the turn (a normal completion or a stop token).
    Completed,
    /// The caller's stop flag interrupted the turn before a terminal token.
    Cancelled,
    /// The stream failed; the message is what the provider or engine reported.
    Failed(String),
}

/// Everything one streamed turn produced.
///
/// It carries the union of what the two interfaces persist, so neither has to
/// re-derive a fact from the event stream: the window reads the text, tool
/// counts and terminal verdict; the Host reads the reasoning trace, the turn's
/// part order, the first-output stamp, summed usage, the injected rows and the
/// automatic checkpoint.
pub(crate) struct TurnOutcome {
    /// The answer's visible text.
    pub text: String,
    /// The visible reasoning trace, when the model produced one.
    pub reasoning: String,
    /// The order the turn's thinking, text and tool calls arrived in.
    pub parts: Vec<TurnPart>,
    /// Provider-reported usage, summed over every model call of the turn.
    pub usage: Option<TurnUsage>,
    /// When the turn's first visible output arrived, in unix seconds.
    pub first_output: Option<u64>,
    /// The context/persona blocks injected into this turn's prompt.
    pub injections: Vec<ContextInjection>,
    /// A checkpoint the context-pressure trigger installed before the turn.
    pub auto_compaction: Option<AutoCompaction>,
    /// How the stream ended.
    pub terminal: TurnTerminal,
    /// Tool calls the turn attempted.
    pub tool_calls: usize,
    /// Calls whose result the engine's envelope reports as a failure.
    pub tool_failures: usize,
    /// Calls whose result is not a failure.
    pub tool_successes: usize,
    /// Model steps the turn took, counting calls and unmatched results.
    pub steps: u64,
}

/// The one-way report of a turn's progress.
///
/// A method here is a fact, not a policy: the observer renders it in its own
/// vocabulary (a window event, a Host progress fact) and never changes what the
/// loop does. Every method has a no-op default so an interface implements only
/// the facts it draws.
#[allow(unused_variables)]
pub(crate) trait TurnObserver {
    /// The context-pressure trigger folded the over-threshold history.
    fn auto_compacted(&mut self, compaction: &AutoCompaction) {}
    /// A model-assisted classification request billed to this turn.
    fn auxiliary_usage(&mut self, prompt: u64, completion: u64, cached: u64) {}
    /// The turn's context/persona was injected into the request.
    fn context_injected(&mut self, injections: &[ContextInjection]) {}
    /// More visible assistant text arrived.
    fn text(&mut self, text: &str) {}
    /// More reasoning text arrived.
    fn reasoning(&mut self, text: &str) {}
    /// The model asked for one tool call.
    fn tool_call(&mut self, step: u64, name: &str, args: &serde_json::Value) {}
    /// A tool call returned.
    fn tool_result(&mut self, step: u64, name: &str, output: &str, duration_ms: u64) {}
    /// One model call reported its usage block.
    fn usage(&mut self, prompt: u64, completion: u64, cached: u64) {}
    /// The turn ended before taking a steered message, so it was handed back.
    fn steer_withdrawn(&mut self, ticket: u64) {}
}

/// Everything [run_turn] needs besides the agent and its input.
pub(crate) struct TurnSpec<'a> {
    /// The one resolution the build used, for the runtime context block.
    pub facts: &'a crate::context::RuntimeFacts,
    /// The turn number and elapsed span for the time-context block.
    pub time: crate::context::TimeFacts,
    /// What the build resolved for memory.
    pub memory_state: crate::context_assembly::MemoryState,
    /// Whether the configuration asked for a complete persona (diagnostics).
    pub persona_complete: bool,
    /// The session the turn belongs to.
    pub session: &'a str,
    /// The rows the turn replays, for the snapshot version.
    pub transcript_len: usize,
    /// Tokens the automatic pressure trigger retains, when it is armed.
    pub auto_retain: Option<usize>,
    /// The action-contract classification to install, when the interface has one.
    ///
    /// A window classifies the reader's own words (lexically, then with one
    /// bounded model second opinion); a Host turn leaves the engine's default in
    /// force. The loop applies whatever the interface decided, at the same point
    /// the window always applied it: after the checkpoint, before the request.
    pub intent: Option<ActionIntent>,
    /// Usage an auxiliary classification request already billed, to report with
    /// the turn's own usage.
    pub auxiliary_usage: Option<(u64, u64, u64)>,
    /// The interface's stop signal, checked at each token boundary.
    pub stop: Option<&'a AtomicBool>,
}

/// Run one turn's model/tool work and report it.
///
/// The caller seeds the agent's session and decides whether a turn may open at
/// all; this owns the rest: the automatic checkpoint, the auxiliary usage
/// report, the context preparation, the stream, tool-call/result pairing, usage
/// accumulation and steering withdrawal. A stream failure is a
/// [TurnTerminal::Failed] outcome rather than an error, so the caller can keep
/// the partial answer the model already wrote.
pub(crate) async fn run_turn<O: TurnObserver>(
    agent: &Agent,
    input: Content,
    spec: TurnSpec<'_>,
    observer: &mut O,
) -> TurnOutcome {
    let no_stop = AtomicBool::new(false);
    let stop = spec.stop.unwrap_or(&no_stop);

    // The reference's automatic trigger is an `agent/pre-step` listener that
    // condenses the oldest balanced span before the request is derived. It runs
    // here, after the window is seeded and before the turn streams, so the
    // first request already carries the checkpoint. A failure or a no-op
    // continues on the un-compacted history, exactly the reference's "log a
    // warning and continue the turn" rule.
    let mut auto_compaction = None;
    if let Some(retain) = spec.auto_retain
        && let Ok(Some(folded)) = agent.compact_now(retain, stop).await
    {
        let compaction = AutoCompaction {
            summary: folded.summary,
            folded: u64::try_from(folded.replaced).unwrap_or(u64::MAX),
            before_tokens: folded.before_tokens,
        };
        observer.auto_compacted(&compaction);
        auto_compaction = Some(compaction);
    }
    if spec.stop.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return empty_outcome(TurnTerminal::Cancelled, auto_compaction);
    }

    // The classifier is a provider request too: its usage joins the turn's
    // totals instead of being billed invisibly.
    if let Some((prompt, completion, cached)) = spec.auxiliary_usage {
        observer.auxiliary_usage(prompt, completion, cached);
    }
    // What this turn asks for, decided once from the reader's own words before
    // the stream opens. The engine uses it for the action contract (one
    // corrective retry when an actionable turn is answered with prose only) and
    // reports it on the turn outcome; it is never serialized to the provider.
    if let Some(intent) = spec.intent {
        agent.set_action_intent(intent);
    }

    // The turn's context is the one shared assembly: runtime facts, the working
    // plan, workspace instructions, memory recall and extension prompts ride in
    // front of the request. Injected after the checkpoint, so the fresh
    // snapshot cannot be summarized into the history it supersedes.
    let injections = crate::runtime::context_prepare::prepare(
        agent,
        &input,
        spec.facts,
        &spec.time,
        spec.memory_state,
        spec.persona_complete,
        spec.session,
        spec.transcript_len,
    )
    .await;
    if !injections.is_empty() {
        observer.context_injected(&injections);
    }

    let mut outcome = TurnOutcome {
        injections,
        auto_compaction,
        ..empty_outcome(TurnTerminal::Completed, None)
    };
    let mut answer = String::new();
    let mut reasoning = String::new();
    let mut parts: Vec<TurnPart> = Vec::new();
    let mut tool_part = 0usize;
    let mut usage: Option<TurnUsage> = None;
    let mut pending: Vec<(u64, String)> = Vec::new();
    let mut steps = 0u64;
    let mut terminal = None;

    {
        let mut stream = agent.stream(input);
        while let Some(item) = stream.next().await {
            if spec.stop.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                terminal = Some(TurnTerminal::Cancelled);
                break;
            }
            match item {
                Ok(StreamToken::Text(text)) => {
                    outcome
                        .first_output
                        .get_or_insert_with(crate::runtime::clock::now_ms);
                    answer.push_str(&text);
                    if !text.is_empty() {
                        match parts.last_mut() {
                            Some(TurnPart::Content(len)) => *len += text.len(),
                            _ => parts.push(TurnPart::Content(text.len())),
                        }
                    }
                    observer.text(&text);
                }
                Ok(StreamToken::ReasoningContent(text)) => {
                    outcome
                        .first_output
                        .get_or_insert_with(crate::runtime::clock::now_ms);
                    reasoning.push_str(&text);
                    if !text.is_empty() {
                        match parts.last_mut() {
                            Some(TurnPart::Thinking(len)) => *len += text.len(),
                            _ => parts.push(TurnPart::Thinking(text.len())),
                        }
                    }
                    observer.reasoning(&text);
                }
                // The engine keeps the state in its turn-local session; the
                // transcript does not persist or replay it.
                Ok(StreamToken::ReasoningState(_)) => {}
                Ok(StreamToken::ToolCall { name, args, .. }) => {
                    outcome
                        .first_output
                        .get_or_insert_with(crate::runtime::clock::now_ms);
                    outcome.tool_calls += 1;
                    steps += 1;
                    pending.push((steps, name.clone()));
                    parts.push(TurnPart::Tool(tool_part));
                    tool_part += 1;
                    observer.tool_call(steps, &name, &args);
                }
                Ok(StreamToken::ToolResult { name, output, ms }) => {
                    // A result without a matching call still belongs to a step
                    // of this turn: the engine may report a call the client
                    // never saw because the call itself was dropped.
                    let step = pending
                        .iter()
                        .position(|(_, tool)| tool == &name)
                        .map(|index| {
                            let (step, _) = pending.remove(index);
                            step
                        })
                        .unwrap_or_else(|| {
                            steps += 1;
                            steps
                        });
                    if tool_result_failed(&output) {
                        outcome.tool_failures += 1;
                    } else {
                        outcome.tool_successes += 1;
                    }
                    observer.tool_result(step, &name, &output, ms);
                }
                Ok(StreamToken::Usage(reported)) => {
                    // Every model call of the turn reports its own usage block;
                    // the turn's figure is their sum.
                    let bucket = usage.get_or_insert_with(TurnUsage::default);
                    bucket.prompt_tokens += u64::from(reported.prompt_tokens);
                    bucket.completion_tokens += u64::from(reported.completion_tokens);
                    let cached = reported
                        .prompt_tokens_details
                        .as_ref()
                        .and_then(|details| details.cached_tokens)
                        .unwrap_or(0);
                    bucket.cached_tokens += u64::from(cached);
                    observer.usage(
                        u64::from(reported.prompt_tokens),
                        u64::from(reported.completion_tokens),
                        u64::from(cached),
                    );
                }
                Ok(StreamToken::Done | StreamToken::Stopped) => {
                    terminal = Some(TurnTerminal::Completed);
                    break;
                }
                Err(error) => {
                    // A stream failure does not erase what the model already
                    // wrote: both interfaces keep the partial answer.
                    terminal = Some(TurnTerminal::Failed(error.to_string()));
                    break;
                }
            }
        }
    }

    // The terminal verdict is held until the mailbox has been handed back: a
    // steer the turn never reached another step for must be restored before the
    // interface starts the next turn from the queue.
    for ticket in agent.take_undelivered_steers() {
        observer.steer_withdrawn(ticket);
    }

    outcome.text = answer;
    outcome.reasoning = reasoning;
    outcome.parts = parts;
    outcome.usage = usage.filter(|usage| !usage.is_empty());
    outcome.steps = steps;
    outcome.terminal = terminal.unwrap_or(TurnTerminal::Completed);
    outcome
}

/// An outcome with no stream work in it, for an early return.
fn empty_outcome(terminal: TurnTerminal, auto_compaction: Option<AutoCompaction>) -> TurnOutcome {
    TurnOutcome {
        text: String::new(),
        reasoning: String::new(),
        parts: Vec::new(),
        usage: None,
        first_output: None,
        injections: Vec::new(),
        auto_compaction,
        terminal,
        tool_calls: 0,
        tool_failures: 0,
        tool_successes: 0,
        steps: 0,
    }
}
