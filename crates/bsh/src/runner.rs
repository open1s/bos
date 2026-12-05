//! Streaming bridge: runs the agent on a Tokio runtime and forwards events.
//!
//! The shell never awaits a model. A turn is a task on the runner's own Tokio
//! runtime that pushes AgentEvents into an async channel the shell polls from
//! the GPUI foreground executor.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agent::Agent;
use react::llm::{ActionIntent, Content};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::model::{ChatMessage, Role};
use crate::runtime::executor::AutoCompaction;
use crate::runtime::turn_core::{TurnObserver, TurnSpec, TurnTerminal, run_turn};

/// One event the runner forwards to the shell.
#[derive(Debug, Clone)]
pub(crate) enum AgentEvent {
    /// More visible assistant text.
    Text(String),
    /// More reasoning text.
    Reasoning(String),
    /// The model called a tool.
    ToolCall {
        /// Tool name.
        name: String,
        /// Serialized arguments.
        args: String,
    },
    /// A tool returned.
    ToolResult {
        /// Tool name.
        name: String,
        /// Tool output.
        output: String,
        /// Milliseconds spent.
        ms: u64,
    },
    /// An action turn ended without a successful tool call.
    ///
    /// The engine already refuses a completion claim after a failed attempt and
    /// reports the outcome; this event carries the same fact to the shell so
    /// the reader sees it in the status row instead of only in a log.
    ActionMissed {
        /// Tool calls the turn attempted.
        tool_calls: usize,
        /// Calls that returned a failure.
        failures: usize,
    },
    /// Provider-reported token usage for the turn.
    Usage {
        /// Prompt tokens.
        prompt: u64,
        /// Completion tokens.
        completion: u64,
        /// Prompt tokens the provider served from its cache.
        cached: u64,
    },
    /// An automatic compaction condensed the over-threshold history.
    ///
    /// This lands before the turn's first token, the same point the reference's
    /// `agent/pre-step` pressure listener runs. `dropped` counts the messages
    /// the summarizer removed from the request window it was handed; the shell
    /// maps that span onto the stored transcript and draws the marker.
    AutoCompacted {
        /// Estimated tokens in the replaced span.
        before: usize,
        /// Messages the checkpoint replaced.
        dropped: usize,
        /// The model-written checkpoint text, unframed.
        summary: String,
    },
    /// The harness auto-injected context/persona into this turn.
    ///
    /// Lands right after the turn frame is injected and before the first token,
    /// so the transcript can draw an inject event naming what the model received.
    ContextInjected {
        /// The injected blocks: persona, runtime context, workspace instructions.
        injections: Vec<crate::model::ContextInjection>,
    },
    /// A steered message was taken by the running turn's next step.
    ///
    /// The ticket is the host identity the message was queued with. It lands
    /// at the step boundary, before that step's first token, so the shell
    /// records the message exactly where the running turn took it.
    Steered {
        /// The host ticket the message was queued with.
        ticket: u64,
    },
    /// The turn ended before taking a steered message, so it was handed back.
    ///
    /// The shell restores the row rather than losing a message the model never
    /// saw. It lands before the terminal event, so a queue drained by the
    /// finished turn already sees it.
    SteerWithdrawn {
        /// The host ticket the message was queued with.
        ticket: u64,
    },
    /// The turn finished.
    Done,
    /// The turn failed.
    Error(String),
}

/// The window's view of a shared turn: every fact becomes an [AgentEvent].
///
/// The loop is the one in [crate::runtime::turn_core]; this adapter is the
/// window's vocabulary for it. It never decides anything - a fact the window
/// does not draw is a no-op default on the trait.
struct EventObserver {
    tx: async_channel::Sender<AgentEvent>,
}

impl EventObserver {
    fn send(&self, event: AgentEvent) {
        let _ = self.tx.send_blocking(event);
    }
}

impl TurnObserver for EventObserver {
    fn auto_compacted(&mut self, compaction: &AutoCompaction) {
        self.send(AgentEvent::AutoCompacted {
            before: compaction.before_tokens,
            dropped: usize::try_from(compaction.folded).unwrap_or(usize::MAX),
            summary: compaction.summary.clone(),
        });
    }

    fn auxiliary_usage(&mut self, prompt: u64, completion: u64, cached: u64) {
        self.send(AgentEvent::Usage {
            prompt,
            completion,
            cached,
        });
    }

    fn context_injected(&mut self, injections: &[crate::model::ContextInjection]) {
        self.send(AgentEvent::ContextInjected {
            injections: injections.to_vec(),
        });
    }

    fn text(&mut self, text: &str) {
        self.send(AgentEvent::Text(text.to_string()));
    }

    fn reasoning(&mut self, text: &str) {
        self.send(AgentEvent::Reasoning(text.to_string()));
    }

    fn tool_call(&mut self, _step: u64, name: &str, args: &serde_json::Value) {
        self.send(AgentEvent::ToolCall {
            name: name.to_string(),
            args: args.to_string(),
        });
    }

    fn tool_result(&mut self, _step: u64, name: &str, output: &str, duration_ms: u64) {
        // The STORE keeps the engine's whole result: the next turn replays it
        // as the model's evidence, and a display cap here truncated the
        // envelope (invalid JSON on replay), which is why a resumed session
        // re-read everything. The view caps when it draws.
        self.send(AgentEvent::ToolResult {
            name: name.to_string(),
            output: output.to_string(),
            ms: duration_ms,
        });
    }

    fn usage(&mut self, prompt: u64, completion: u64, cached: u64) {
        self.send(AgentEvent::Usage {
            prompt,
            completion,
            cached,
        });
    }

    fn steer_withdrawn(&mut self, ticket: u64) {
        self.send(AgentEvent::SteerWithdrawn { ticket });
    }
}

/// Owns the Tokio runtime and the in-flight turns.
pub(crate) struct Runner {
    rt: Runtime,
    tasks: HashMap<String, JoinHandle<()>>,
    stops: HashMap<String, Arc<AtomicBool>>,
    /// When each session's previous turn was prepared, for the time-context's
    /// elapsed span. A session's first turn has no preceding message.
    prepared: HashMap<String, u64>,
}

impl Runner {
    /// Create a runner with its own multi-thread runtime.
    pub(crate) fn new() -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("bsh builds its tokio runtime");
        Self {
            rt,
            tasks: HashMap::new(),
            stops: HashMap::new(),
            prepared: HashMap::new(),
        }
    }

    /// Run a detached child task on the same runtime the turns use.
    ///
    /// GPUI's executor is not a Tokio runtime, so a child turn that awaits a
    /// Tokio timer (the engine's LLM timeout) must be spawned here.
    pub(crate) fn spawn_task<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.rt.spawn(future)
    }

    /// Abort the in-flight stream for a session, if any.
    pub(crate) fn stop(&mut self, session_id: &str) {
        if let Some(flag) = self.stops.remove(session_id) {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(task) = self.tasks.remove(session_id) {
            task.abort();
        }
    }

    /// Re-seed the agent session from the stored transcript.
    ///
    /// The replay itself is shared with the Host executor
    /// ([`crate::runtime::transcript`]): a window turn and a terminal turn must
    /// read the same rows, including tool results and images.
    pub(crate) fn seed_session(agent: &Agent, transcript: &[ChatMessage]) {
        crate::runtime::transcript::seed_session(agent, transcript);
    }

    /// Start streaming a turn, returning the event receiver.
    /// The tokio runtime bsh drives blocking-capable I/O on.
    ///
    /// The gpui executor has no reactor, so a reqwest call started from a
    /// view has to be handed to this runtime and posted back.
    pub(crate) fn rt(&self) -> &Runtime {
        &self.rt
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        &mut self,
        session_id: &str,
        agent: Arc<Agent>,
        input: Content,
        transcript: Vec<ChatMessage>,
        facts: crate::context::RuntimeFacts,
        auto_retain: Option<usize>,
        memory_state: crate::context_assembly::MemoryState,
        persona_complete: bool,
        capture: Option<Arc<crate::memory_capture::CaptureHandle>>,
    ) -> async_channel::Receiver<AgentEvent> {
        self.stop(session_id);
        Self::seed_session(&agent, &transcript);

        // The time-context facts, sampled once per turn preparation: the turn
        // number counted from the reader's own prompts, and the span since
        // this session's previous preparation (unavailable on a first turn).
        let turn = transcript
            .iter()
            .filter(|message| message.role == Role::User)
            .count()
            + 1;
        let prepared_at = crate::runtime::clock::now();
        let elapsed = self
            .prepared
            .insert(session_id.to_string(), prepared_at)
            .map(|previous| prepared_at.saturating_sub(previous));
        let time = crate::context::TimeFacts { turn, elapsed };
        // The agent may outlive a turn, and its capability shims are built
        // once; stamp every call this turn makes with the current turn id.
        agent.set_capability_turn(format!("turn-{turn}"));

        // Owned copies for the spawned task: the capture evidence outlives
        // the method body (issue #343).
        let session = session_id.to_string();
        let (tx, rx) = async_channel::unbounded();
        // The turn's delivery sink, installed before the stream starts: the
        // agent reports a steered ticket at the step that takes it, which is
        // the moment the shell records the message. It belongs to this turn -
        // the next turn builds a fresh agent and installs its own sink.
        let steered = tx.clone();
        agent.on_steered(move |ticket| {
            let _ = steered.try_send(AgentEvent::Steered { ticket });
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stop_task = stop.clone();
        let handle = self.rt.spawn(async move {
            // What this turn asks for, decided once from the reader's own
            // words before the stream opens. The engine uses it for the action
            // contract (one corrective retry when an actionable turn is
            // answered with prose only) and reports it on the turn outcome; it
            // is never serialized to the provider.
            let text = input.as_text().unwrap_or_default().to_string();
            // A goal round is work by definition. The lexical classifier reads
            // its framing (the objective and the round instruction) as an
            // explanation, which switched the action contract OFF and let a
            // round run thousands of steps without ever nudging the model to
            // write; the wrapper is the one input whose intent is known.
            let mut intent = if text.trim_start().starts_with("<goal_round>") {
                ActionIntent::Action
            } else {
                crate::intent::classify(&text)
            };
            // The lexical classifier is fast but has no semantics; an
            // unclassified message gets one semantic second opinion from the
            // configured model (bounded, cached, and abandoned on any error).
            // Very short messages are greetings and skip the call.
            // A slash-command invocation is already an explicit action; its
            // composed block is not a message to classify semantically.
            if intent == ActionIntent::Unknown
                && text.trim().chars().count() >= 12
                && !text.contains("<extension_command")
                && let Some(classified) = agent.classify_intent_with_model(&text).await
            {
                intent = classified;
            }
            // The classifier is a provider request too: its usage joins the
            // turn's totals instead of being billed invisibly.
            let auxiliary_usage = agent.take_auxiliary_usage().map(|usage| {
                (
                    u64::from(usage.prompt_tokens),
                    u64::from(usage.completion_tokens),
                    u64::from(usage.cached_tokens),
                )
            });
            // One shared loop runs the turn; this adapter renders its facts as
            // the events the shell already draws. Journaling, the transcript and
            // memory capture stay here, with the view that owns them.
            let mut observer = EventObserver { tx: tx.clone() };
            let spec = TurnSpec {
                facts: &facts,
                time,
                memory_state,
                persona_complete,
                session: &session,
                transcript_len: transcript.len(),
                auto_retain,
                intent: Some(intent),
                auxiliary_usage,
                stop: Some(&stop_task),
            };
            let outcome = run_turn(&agent, input, spec, &mut observer).await;
            // An action turn that called no tool, or whose every call failed,
            // ends on prose the reader cannot trust as work. The engine refuses
            // the completion claim and logs it; this carries the same fact to
            // the status row so it is visible where the answer is read.
            if outcome.terminal == TurnTerminal::Completed {
                if intent == ActionIntent::Action && outcome.tool_successes == 0 {
                    let _ = tx.send_blocking(AgentEvent::ActionMissed {
                        tool_calls: outcome.tool_calls,
                        failures: outcome.tool_failures,
                    });
                }
                // Governed capture at the completed-turn boundary (issue #343):
                // only a Done turn offers evidence - a stopped or failed turn
                // does not - and the capture runs ASYNCHRONOUSLY beside the
                // terminal event, so a capture failure never invalidates the
                // turn.
                if let Some(capture) = &capture {
                    let evidence = agent::memory::capture::TurnEvidence {
                        user_text: text.clone(),
                        assistant_text: outcome.text.clone(),
                        session: Some(session.clone()),
                        turn: Some(format!("t{}", turn)),
                        tool_evidence: Vec::new(),
                    };
                    capture.spawn(&tokio::runtime::Handle::current(), evidence);
                }
                let _ = tx.send_blocking(AgentEvent::Done);
            } else if let TurnTerminal::Failed(message) = &outcome.terminal {
                let _ = tx.send_blocking(AgentEvent::Error(message.clone()));
            }
        });
        self.tasks.retain(|_, task| !task.is_finished());
        self.tasks.insert(session_id.to_string(), handle);
        self.stops.insert(session_id.to_string(), stop);
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::turn_core::tool_result_failed;
    use std::time::Duration;

    #[test]
    fn a_failed_tool_result_is_recognised() {
        assert!(tool_result_failed("Error: permission denied"));
        assert!(tool_result_failed(
            "{\"success\":false,\"stderr\":\"boom\"}"
        ));
        assert!(!tool_result_failed("{\"success\":true}"));
        assert!(!tool_result_failed("plain output"));
        // A shell command's non-zero exit is a process report: the tool call
        // completed, and the prompt tells the model to read `exit_code`.
        assert!(!tool_result_failed(
            "{\"stdout\":\"\",\"stderr\":\"\",\"exit_code\":1,\"success\":false}"
        ));
    }

    /// A plan in the agent's own store becomes the request's plan block; an
    /// empty store adds nothing.
    #[test]
    fn a_plan_becomes_a_context_block_for_the_request() {
        let provider = std::sync::Arc::new(agent::agent::agentic::LlmProvider::new());
        let agent = Agent::new(agent::AgentConfig::default(), provider);
        assert!(
            crate::runtime::context_prepare::plan_context_block(&agent).is_none(),
            "no plan, no block"
        );
        agent.plan().replace(vec![
            agent::tools::PlanItem {
                text: "Read the file".to_string(),
                status: agent::tools::PlanStatus::Completed,
            },
            agent::tools::PlanItem {
                text: "Edit it".to_string(),
                status: agent::tools::PlanStatus::InProgress,
            },
        ]);
        let block =
            crate::runtime::context_prepare::plan_context_block(&agent).expect("the plan block");
        assert_eq!(block.source, crate::context_assembly::ContextSource::Plan);
        assert_eq!(block.trust, crate::context_assembly::Trust::HostAuthority);
        assert!(
            block.text.contains("[completed] Read the file"),
            "{}",
            block.text
        );
        assert!(
            block.text.contains("[in_progress] Edit it"),
            "{}",
            block.text
        );
    }

    /// A child turn awaits the engine's Tokio timeout; it must run on the
    /// runner's runtime rather than GPUI's non-Tokio executor.
    #[test]
    fn a_child_task_gets_the_tokio_runtime() {
        let runner = Runner::new();
        let handle = runner.spawn_task(async {
            tokio::time::timeout(Duration::from_millis(5), async {})
                .await
                .is_ok()
        });
        let result = futures::executor::block_on(handle).expect("the child task ran");
        assert!(result, "the timeout completed");
    }

    /// A local vendor the automatic-compaction test can drive: the completion
    /// call answers with a checkpoint body, the stream answers with visible
    /// chunks and a Done.
    struct SummaryMock;

    fn summary_response(text: &str) -> react::llm::LlmResponse {
        use react::llm::vendor::{ChatCompletionResponse, ChatMessage, Choice, Usage};
        react::llm::LlmResponse::OpenAI(ChatCompletionResponse {
            id: "summary-mock".to_string(),
            object: "chat.completion".to_string(),
            created: 1,
            model: "mock-model".to_string(),
            choices: vec![Choice {
                index: 0,
                message: ChatMessage {
                    role: "assistant".to_string(),
                    content: Some(text.to_string()),
                    tool_calls: None,
                    function_call: None,
                    reasoning_content: None,
                    extra: serde_json::Value::Object(serde_json::Map::new()),
                },
                finish_reason: Some("stop".to_string()),
                stop_reason: None,
                logprobs: None,
            }],
            usage: Some(Usage {
                prompt_tokens: 1,
                completion_tokens: 1,
                total_tokens: 2,
                prompt_tokens_details: None,
            }),
            system_fingerprint: None,
            nvext: None,
        })
    }

    #[async_trait::async_trait]
    impl agent::LlmClient<agent::agent::AgentSession, agent::agent::AgentReactContext> for SummaryMock {
        async fn complete(
            &self,
            _persona: Option<String>,
            _req: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> react::llm::LlmResponseResult {
            Ok(summary_response(
                "## Primary Request and Intent\n- finish the turn\n\n\
                 ## Key Technical Concepts\n- compaction\n\n\
                 ## Files and Code\n- runner\n\n\
                 ## Errors and Fixes\n- none\n\n\
                 ## Pending Jobs\n- none\n\n\
                 ## Current Work\n- auto checkpoint\n\n\
                 ## Next Step\n- stream\n\n\
                 ## Critical Context\n- auto checkpoint",
            ))
        }

        async fn stream_complete(
            &self,
            _persona: Option<String>,
            _req: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> Result<react::llm::TokenStream, react::llm::LlmError> {
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(react::llm::StreamToken::Text("chunk1".to_string())),
                Ok(react::llm::StreamToken::Done),
            ])))
        }

        fn provider_name(&self) -> &'static str {
            "summary-mock"
        }
    }

    /// The automatic trigger runs BEFORE the turn streams: the summarizer
    /// installs its checkpoint on the agent, the runner reports AutoCompacted,
    /// and the streamed reply follows. This is the seam `spawn_turn` arms when
    /// the priced request reaches the workspace ceiling.
    #[test]
    fn an_over_threshold_turn_compacts_automatically_before_streaming() {
        use crate::model::ChatMessage;
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor("mock".to_string(), Box::new(SummaryMock));
        let agent = std::sync::Arc::new(agent::agent::Agent::new(
            agent::agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            std::sync::Arc::new(provider),
        ));
        let long = "detail ".repeat(200);
        let transcript = vec![
            ChatMessage::user(format!("one {long}")),
            ChatMessage::assistant(),
            ChatMessage::user(format!("two {long}")),
            ChatMessage::assistant(),
            ChatMessage::user(format!("three {long}")),
            ChatMessage::assistant(),
        ];
        let mut transcript = transcript;
        for (index, marker) in [(1, "r1"), (3, "r2"), (5, "r3")] {
            transcript[index].text = format!("{marker} {long}");
        }
        let mut runner = Runner::new();
        let rx = runner.spawn(
            "auto-turn",
            agent.clone(),
            react::llm::Content::Text("go".to_string()),
            transcript,
            crate::context::RuntimeFacts {
                cwd: String::new(),
                confined: true,
                sandbox_reason: None,
                permission: "workspace-write".to_string(),
                preset: "standard".to_string(),
                presets_disabled: false,
            },
            Some(0),
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        );
        let events = futures::executor::block_on(async {
            let mut events = Vec::new();
            while let Ok(event) = rx.recv().await {
                let terminal = matches!(event, AgentEvent::Done | AgentEvent::Error(_));
                events.push(event);
                if terminal {
                    break;
                }
            }
            events
        });
        assert!(
            matches!(
                events.first(),
                Some(AgentEvent::AutoCompacted { dropped: 5, before: _, summary })
                    if summary.contains("auto checkpoint")
            ),
            "the first event is the automatic compaction: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Text(text) if text == "chunk1")),
            "the turn still streams after the checkpoint"
        );
        let session = agent.session();
        let messages = session.messages();
        // The turn's frame is injected at the HEAD of the request (the stable
        // prefix a provider cache can hit across turns), so the checkpoint
        // follows the snapshot instead of occupying slot 0.
        let checkpoint = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    react::LlmMessage::User { content }
                        if content.as_text().is_some_and(|text| {
                            text.contains("<compacted-summary>")
                                && text.contains("auto checkpoint")
                        })
                )
            })
            .expect("the checkpoint is a user message");
        assert!(
            messages[..checkpoint].iter().all(|message| matches!(
                message,
                react::LlmMessage::Developer { content }
                    if content.starts_with(crate::context::RUNTIME_CONTEXT_PREAMBLE)
                        || content.starts_with(crate::context::TIME_CONTEXT_PREAMBLE)
            )),
            "only the injected developer frame precedes the checkpoint: {messages:?}"
        );
        assert!(
            matches!(
                messages.get(checkpoint + 1),
                Some(react::LlmMessage::Assistant { content }) if content.starts_with("r3")
            ),
            "the retained tail survives the automatic checkpoint"
        );
    }

    /// A vendor that records the text row and role of the request the engine
    /// builds.
    ///
    /// Recording the session at the stream call proves the injected context is
    /// what the provider would receive, not merely a value the shell stored -
    /// including that context is a system row and the reader's line is the only
    /// user row (issue #434).
    struct ContextCapturingLlm(Arc<std::sync::Mutex<Vec<(&'static str, String)>>>);

    /// The (role, text) rows one turn's provider request carried.
    type CapturedRows = Arc<std::sync::Mutex<Vec<(&'static str, String)>>>;

    /// The row texts, in wire order.
    fn captured_text(rows: &CapturedRows) -> Vec<String> {
        rows.lock()
            .unwrap()
            .iter()
            .map(|(_, text)| text.clone())
            .collect()
    }

    /// The row roles, in wire order.
    fn captured_roles(rows: &CapturedRows) -> Vec<&'static str> {
        rows.lock().unwrap().iter().map(|(role, _)| *role).collect()
    }

    #[async_trait::async_trait]
    impl agent::LlmClient<agent::agent::AgentSession, agent::agent::AgentReactContext>
        for ContextCapturingLlm
    {
        async fn complete(
            &self,
            _persona: Option<String>,
            _req: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> react::llm::LlmResponseResult {
            Ok(summary_response("ok"))
        }

        async fn stream_complete(
            &self,
            _persona: Option<String>,
            _req: react::llm::LlmRequest,
            session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> Result<react::llm::TokenStream, react::llm::LlmError> {
            *self.0.lock().unwrap() = session
                .messages()
                .iter()
                .filter_map(|message| match message {
                    react::LlmMessage::System { content } => Some(("system", content.clone())),
                    react::LlmMessage::Developer { content } => {
                        Some(("developer", content.clone()))
                    }
                    react::LlmMessage::User { content } => {
                        content.as_text().map(|text| ("user", text.to_string()))
                    }
                    _ => None,
                })
                .collect();
            // A real turn says something; an empty stream would trip the
            // engine's blank-answer retry and add a harness note this test is
            // not about.
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(react::llm::StreamToken::Text("ok".to_string())),
                Ok(react::llm::StreamToken::Done),
            ])))
        }

        fn provider_name(&self) -> &'static str {
            "context-capturing-mock"
        }
    }

    /// A provider that declares the DeepSeek pass-back requirement without
    /// speaking the wire: enough to prove the seed and the engine keep the
    /// transcript's reasoning for a later turn.
    struct ReplayRequiredMock {
        seen: Arc<std::sync::Mutex<Vec<react::llm::ProviderRequest>>>,
    }

    #[async_trait::async_trait]
    impl agent::LlmClient<agent::agent::AgentSession, agent::agent::AgentReactContext>
        for ReplayRequiredMock
    {
        async fn complete(
            &self,
            _persona: Option<String>,
            _req: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> react::llm::LlmResponseResult {
            Ok(summary_response("ok"))
        }

        async fn stream_complete(
            &self,
            _persona: Option<String>,
            req: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> Result<react::llm::TokenStream, react::llm::LlmError> {
            if let Some(snapshot) = req.provider_request {
                self.seen.lock().unwrap().push(snapshot);
            }
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(react::llm::StreamToken::Text("ok".to_string())),
                Ok(react::llm::StreamToken::Done),
            ])))
        }

        fn provider_name(&self) -> &'static str {
            "replay-required-mock"
        }

        fn replays_reasoning_across_turns(&self, _model: &str) -> bool {
            true
        }
    }

    fn replay_agent(
        seen: Arc<std::sync::Mutex<Vec<react::llm::ProviderRequest>>>,
    ) -> Arc<agent::Agent> {
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor("mock".to_string(), Box::new(ReplayRequiredMock { seen }));
        Arc::new(agent::Agent::new(
            agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        ))
    }

    fn workspace(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bsh-runner-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.subsec_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch workspace");
        dir
    }

    /// Records the typed provider request the engine actually sent.
    struct RequestCapturingLlm(Arc<std::sync::Mutex<Vec<react::llm::ProviderRequest>>>);

    #[async_trait::async_trait]
    impl agent::LlmClient<agent::agent::AgentSession, agent::agent::AgentReactContext>
        for RequestCapturingLlm
    {
        async fn complete(
            &self,
            _persona: Option<String>,
            request: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> react::llm::LlmResponseResult {
            if let Some(snapshot) = request.provider_request.clone() {
                self.0.lock().unwrap().push(snapshot);
            }
            Ok(summary_response("ok"))
        }

        async fn stream_complete(
            &self,
            _persona: Option<String>,
            request: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> Result<react::llm::TokenStream, react::llm::LlmError> {
            if let Some(snapshot) = request.provider_request.clone() {
                self.0.lock().unwrap().push(snapshot);
            }
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(react::llm::StreamToken::Text("ok".to_string())),
                Ok(react::llm::StreamToken::Done),
            ])))
        }

        fn provider_name(&self) -> &'static str {
            "request-capturing-mock"
        }
    }

    /// A provider that scripts the reasoning blocks and tool calls of a
    /// two-step tool loop, then answers the next turn. It records every typed
    /// request so the test can assert exactly what each step replayed.
    struct ReasoningLifecycleLlm {
        seen: Arc<std::sync::Mutex<Vec<react::llm::ProviderRequest>>>,
        step: std::sync::atomic::AtomicUsize,
    }

    fn lifecycle_state(signature: &str) -> react::llm::ReasoningState {
        react::llm::ReasoningState::new(
            "anthropic",
            serde_json::json!({ "type": "thinking", "signature": signature }),
        )
    }

    /// The reasoning blocks a request carried, in wire order.
    fn reasoning_blocks(
        messages: &[react::LlmMessage],
    ) -> Vec<(String, Option<react::llm::ReasoningState>)> {
        messages
            .iter()
            .filter_map(|message| match message {
                react::LlmMessage::AssistantReasoning {
                    content,
                    provider_state,
                } => Some((content.clone(), provider_state.clone())),
                _ => None,
            })
            .collect()
    }

    #[async_trait::async_trait]
    impl agent::LlmClient<agent::agent::AgentSession, agent::agent::AgentReactContext>
        for ReasoningLifecycleLlm
    {
        async fn complete(
            &self,
            _persona: Option<String>,
            _req: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> react::llm::LlmResponseResult {
            Err(react::llm::LlmError::Other(
                "this fixture streams".to_string(),
            ))
        }

        async fn stream_complete(
            &self,
            _persona: Option<String>,
            request: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> Result<react::llm::TokenStream, react::llm::LlmError> {
            if let Some(snapshot) = request.provider_request.clone() {
                self.seen.lock().unwrap().push(snapshot);
            }
            let index = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let tokens: Vec<Result<react::llm::StreamToken, react::llm::LlmError>> = match index {
                0 => vec![
                    Ok(react::llm::StreamToken::ReasoningContent(
                        "alpha".to_string(),
                    )),
                    Ok(react::llm::StreamToken::ReasoningState(lifecycle_state(
                        "sig-alpha",
                    ))),
                    Ok(react::llm::StreamToken::ToolCall {
                        name: "echo".to_string(),
                        args: serde_json::json!({ "n": 1 }),
                        id: Some("call-alpha".to_string()),
                    }),
                    Ok(react::llm::StreamToken::Done),
                ],
                1 => vec![
                    Ok(react::llm::StreamToken::ReasoningContent(
                        "beta".to_string(),
                    )),
                    Ok(react::llm::StreamToken::ReasoningState(lifecycle_state(
                        "sig-beta",
                    ))),
                    Ok(react::llm::StreamToken::ToolCall {
                        name: "echo".to_string(),
                        args: serde_json::json!({ "n": 2 }),
                        id: Some("call-beta".to_string()),
                    }),
                    Ok(react::llm::StreamToken::Done),
                ],
                2 => vec![
                    Ok(react::llm::StreamToken::Text("finished".to_string())),
                    Ok(react::llm::StreamToken::Done),
                ],
                _ => vec![
                    Ok(react::llm::StreamToken::Text("second answer".to_string())),
                    Ok(react::llm::StreamToken::Done),
                ],
            };
            Ok(Box::pin(futures::stream::iter(tokens)))
        }

        fn supports_tools(&self) -> bool {
            true
        }

        fn provider_name(&self) -> &'static str {
            "reasoning-lifecycle-mock"
        }
    }

    /// Records the tool names the provider request actually carried.
    struct AdmissionCapturingLlm(Arc<std::sync::Mutex<Vec<Vec<String>>>>);

    #[async_trait::async_trait]
    impl agent::LlmClient<agent::agent::AgentSession, agent::agent::AgentReactContext>
        for AdmissionCapturingLlm
    {
        async fn complete(
            &self,
            _persona: Option<String>,
            _req: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> react::llm::LlmResponseResult {
            Ok(summary_response("ok"))
        }

        async fn stream_complete(
            &self,
            _persona: Option<String>,
            request: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> Result<react::llm::TokenStream, react::llm::LlmError> {
            let names = request
                .provider_request
                .as_ref()
                .map(|request| request.tools.iter().map(|tool| tool.name.clone()).collect())
                .unwrap_or_default();
            self.0.lock().unwrap().push(names);
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(react::llm::StreamToken::Text("ok".to_string())),
                Ok(react::llm::StreamToken::Done),
            ])))
        }

        fn provider_name(&self) -> &'static str {
            "admission-capturing-mock"
        }
    }

    fn capturing_agent(seen: CapturedRows) -> Arc<agent::Agent> {
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor("mock".to_string(), Box::new(ContextCapturingLlm(seen)));
        Arc::new(agent::Agent::new(
            agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        ))
    }

    fn drain(receiver: async_channel::Receiver<AgentEvent>) {
        futures::executor::block_on(async {
            while let Ok(event) = receiver.recv().await {
                if matches!(event, AgentEvent::Done | AgentEvent::Error(_)) {
                    break;
                }
            }
        });
    }

    /// The first context row of a turn is the runtime snapshot; the workspace
    /// instructions follow it; the reader's own line comes last. Context rows
    /// are system messages, never user messages (issue #434).
    #[test]
    fn the_first_context_row_of_a_turn_carries_the_live_facts() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = capturing_agent(seen.clone());
        let root = workspace("context");
        std::fs::write(root.join("AGENTS.md"), "workspace rule").expect("the file");
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let mut runner = Runner::new();
        let receiver = runner.spawn(
            "context-turn",
            agent,
            react::llm::Content::Text("go".to_string()),
            Vec::new(),
            facts,
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        );
        drain(receiver);
        let rows = captured_text(&seen);
        assert_eq!(
            rows.len(),
            4,
            "snapshot, time, instructions, input: {rows:?}"
        );
        assert_eq!(
            captured_roles(&seen),
            vec!["developer", "developer", "developer", "user"],
            "context is developer instruction; only the reader's line is a user row"
        );
        assert!(
            rows[0].starts_with(crate::context::RUNTIME_CONTEXT_PREAMBLE),
            "the first context row is the snapshot: {}",
            rows[0]
        );
        assert!(
            rows[1].starts_with(crate::context::TIME_CONTEXT_PREAMBLE),
            "the time-context follows the snapshot: {}",
            rows[1]
        );
        assert!(
            rows[0].contains(&format!("Current working directory: {root:?}.")),
            "{}",
            rows[0]
        );
        assert!(rows[0].contains("Sandbox: confined to the workspace."));
        assert!(rows[0].contains("Permission: workspace-write."));
        assert!(rows[0].contains("Agent preset: standard."));
        assert!(
            rows[2].contains("Instructions from: AGENTS.md") && rows[2].contains("workspace rule"),
            "the instruction message follows the frame: {}",
            rows[2]
        );
        // Issue #411: the request text is rendered from the typed snapshot, so
        // every injected block carries its source and trust boundary.
        assert!(
            rows[0]
                .ends_with("<!-- bsh-context source=\"host-runtime\" trust=\"host-authority\" -->"),
            "the runtime block names its host authority: {}",
            rows[0]
        );
        assert!(
            rows[1]
                .ends_with("<!-- bsh-context source=\"time-context\" trust=\"host-authority\" -->"),
            "the time block names its host authority: {}",
            rows[1]
        );
        assert!(
            rows[2].ends_with(
                "<!-- bsh-context source=\"workspace-instructions\" trust=\"untrusted-data\" -->"
            ),
            "the workspace block is explicitly untrusted data: {}",
            rows[2]
        );
        // Sources that stay in the system prompt are still named in the
        // request manifest, so the adapter boundary can tell them apart.
        assert!(
            rows[0].contains("BSH-CONTEXT-MANIFEST-V1"),
            "the request carries the typed manifest: {}",
            rows[0]
        );
        assert!(
            rows[0].contains("\"source\":\"persona\""),
            "the persona is named in the manifest"
        );
        assert!(
            rows[0].contains("\"source\":\"workspace-instructions\""),
            "the workspace source is named in the manifest"
        );
        assert_eq!(rows[3], "go", "the reader's line is last and unframed");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The captured shape of issue #435: a plain greeting must not advertise
    /// the workspace roster. Discovery (and the skill loader) is all it gets.
    #[test]
    fn a_plain_chat_request_carries_only_the_discovery_surface() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor(
            "mock".to_string(),
            Box::new(AdmissionCapturingLlm(seen.clone())),
        );
        let mut agent = agent::Agent::new(
            agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        );
        agent.add_tool(Arc::new(agent::tools::FunctionTool::new(
            "read_file",
            "read a file",
            serde_json::json!({"type": "object"}),
            |_args| Ok(serde_json::json!({"ok": true})),
        )));
        agent.set_initial_tool_scope(react::tool::admission::InitialToolScope::new(
            ["read_file"],
            Vec::<String>::new(),
        ));
        let root = workspace("admission-chat");
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let mut runner = Runner::new();
        let receiver = runner.spawn(
            "admission-chat-turn",
            Arc::new(agent),
            react::llm::Content::Text("hello 8888".to_string()),
            Vec::new(),
            facts,
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        );
        drain(receiver);
        let requests = seen.lock().unwrap();
        let names = requests.last().expect("the provider request was captured");
        assert!(
            names.iter().any(|name| name == "find_tool"),
            "discovery is advertised: {names:?}"
        );
        assert!(
            !names.iter().any(|name| name == "read_file"),
            "the workspace reader is not advertised for a greeting: {names:?}"
        );
        assert!(names.len() <= 2, "only discovery surfaces: {names:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A work request carries the workspace core initially; a specialist is
    /// withheld until discovery (issue #435).
    #[test]
    fn a_work_request_carries_the_core_and_withholds_a_specialist() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor(
            "mock".to_string(),
            Box::new(AdmissionCapturingLlm(seen.clone())),
        );
        let mut agent = agent::Agent::new(
            agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        );
        for name in ["read_file", "federation_search"] {
            agent.add_tool(Arc::new(agent::tools::FunctionTool::new(
                name,
                "a tool",
                serde_json::json!({"type": "object"}),
                |_args| Ok(serde_json::json!({"ok": true})),
            )));
        }
        agent.set_initial_tool_scope(react::tool::admission::InitialToolScope::new(
            ["read_file"],
            Vec::<String>::new(),
        ));
        let root = workspace("admission-work");
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let mut runner = Runner::new();
        let receiver = runner.spawn(
            "admission-work-turn",
            Arc::new(agent),
            react::llm::Content::Text("fix the retry logic".to_string()),
            Vec::new(),
            facts,
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        );
        drain(receiver);
        let requests = seen.lock().unwrap();
        let names = requests.last().expect("the provider request was captured");
        assert!(
            names.iter().any(|name| name == "read_file"),
            "the core reader is initial: {names:?}"
        );
        assert!(
            names.iter().any(|name| name == "find_tool"),
            "discovery is advertised next to the core: {names:?}"
        );
        assert!(
            !names.iter().any(|name| name == "federation_search"),
            "the specialist stays out of the initial array: {names:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A goal round is work by definition. The lexical classifier read its
    /// framing as an explanation, which switched the action contract off and
    /// let a round run thousands of steps without a nudge.
    #[test]
    fn a_goal_round_is_classified_as_action() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor("mock".to_string(), Box::new(AdmissionCapturingLlm(seen)));
        let agent = Arc::new(agent::Agent::new(
            agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        ));
        let root = workspace("goal-intent");
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let mut runner = Runner::new();
        let rx = runner.spawn(
            "goal-intent",
            agent.clone(),
            react::llm::Content::Text(crate::state::goal_round_input("ship it", 1, 256)),
            Vec::new(),
            facts,
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        );
        drain(rx);
        assert_eq!(
            agent.action_intent(),
            ActionIntent::Action,
            "the goal wrapper is known to be work"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn devkit_prompt() -> agent::agent::ConditionalPrompt {
        agent::agent::ConditionalPrompt {
            owner: "com.example.devkit".to_string(),
            owner_name: "Extension DevKit".to_string(),
            version: "1.2.0".to_string(),
            trust: "community".to_string(),
            id: "guide".to_string(),
            kind: "prompt".to_string(),
            description: "Extension DevKit workflow".to_string(),
            text: "DEVKIT-BODY: design, build, validate, publish.".to_string(),
            scope: Vec::new(),
            triggers: vec![
                "extension".to_string(),
                "devkit".to_string(),
                "design".to_string(),
                "build".to_string(),
                "validate".to_string(),
                "publish".to_string(),
            ],
            commands: vec!["devkit__scaffold".to_string()],
            tools: vec!["devkit__scaffold".to_string(), "scaffold".to_string()],
            tool_namespace: "devkit".to_string(),
            diagnostic: None,
        }
    }

    fn request_capturing_agent(
        seen: Arc<std::sync::Mutex<Vec<react::llm::ProviderRequest>>>,
    ) -> Arc<agent::Agent> {
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor("mock".to_string(), Box::new(RequestCapturingLlm(seen)));
        Arc::new(agent::Agent::new(
            agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        ))
    }

    fn spawn_turn(
        runner: &mut Runner,
        id: &str,
        agent: Arc<agent::Agent>,
        text: &str,
        root: &std::path::Path,
    ) -> async_channel::Receiver<AgentEvent> {
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        runner.spawn(
            id,
            agent,
            react::llm::Content::Text(text.to_string()),
            Vec::new(),
            facts,
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        )
    }

    /// A greeting does not carry an installed extension's workflow body: the
    /// manifest names the omission and its reason (issue #436).
    #[test]
    fn a_greeting_does_not_inject_extension_instructions() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = request_capturing_agent(seen.clone());
        agent.add_conditional_prompt(devkit_prompt());
        let root = workspace("extension-chat");
        let mut runner = Runner::new();
        let receiver = spawn_turn(&mut runner, "extension-chat", agent, "hello 8888", &root);
        drain(receiver);

        let requests = seen.lock().unwrap();
        let request = requests.last().expect("a recorded request");
        let messages = format!("{:?}", request.messages);
        assert!(
            !messages.contains("DEVKIT-BODY"),
            "the body is not a message: {messages}"
        );
        assert!(
            !request
                .wire_system_prompt()
                .is_some_and(|prompt| prompt.contains("DEVKIT-BODY")),
            "the body is not the system prompt"
        );
        assert!(
            request
                .manifest
                .contains("com.example.devkit@1.2.0#guide#prompt"),
            "the manifest names the omitted contribution: {}",
            request.manifest
        );
        assert!(
            request
                .manifest
                .contains("not relevant to this contribution"),
            "the manifest carries the omission reason: {}",
            request.manifest
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A deferred extension capability is absent from the initial array but
    /// still admitted; on a work turn it activates the extension's guidance
    /// (issue #436 review).
    #[test]
    fn an_admitted_deferred_capability_activates_the_extension() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor(
            "mock".to_string(),
            Box::new(RequestCapturingLlm(seen.clone())),
        );
        let mut agent = agent::Agent::new(
            agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        );
        agent.add_tool(Arc::new(agent::tools::FunctionTool::new(
            "devkit__scaffold",
            "scaffold a package",
            serde_json::json!({"type": "object"}),
            |_args| Ok(serde_json::json!({"ok": true})),
        )));
        // The tool is admitted but withheld from the initial array.
        agent.set_initial_tool_scope(react::tool::admission::InitialToolScope::new(
            ["read_file"],
            Vec::<String>::new(),
        ));
        agent.add_conditional_prompt(devkit_prompt());
        let root = workspace("extension-capability");
        let mut runner = Runner::new();
        let receiver = spawn_turn(
            &mut runner,
            "extension-capability",
            Arc::new(agent),
            "run devkit__scaffold for this build",
            &root,
        );
        drain(receiver);

        let requests = seen.lock().unwrap();
        let messages = format!("{:?}", requests.last().expect("a request").messages);
        assert!(
            messages.contains("DEVKIT-BODY"),
            "the admitted capability activates its guidance: {messages}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Contributions are selected one by one: a task that matches only the
    /// later contribution includes it and reports the first as omitted, with
    /// each contribution's own reason (issue #436 review).
    #[test]
    fn extension_contributions_are_selected_and_reported_individually() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = request_capturing_agent(seen.clone());
        let mut guide = devkit_prompt();
        guide.id = "guide".to_string();
        guide.text = "GUIDE-BODY".to_string();
        guide.triggers = vec!["extension".to_string(), "build".to_string()];
        let mut checklist = devkit_prompt();
        checklist.id = "checklist".to_string();
        checklist.text = "CHECKLIST-BODY".to_string();
        checklist.triggers = vec!["checklist".to_string(), "validate".to_string()];
        agent.add_conditional_prompt(guide);
        agent.add_conditional_prompt(checklist);

        let root = workspace("extension-contributions");
        let mut runner = Runner::new();
        let receiver = spawn_turn(
            &mut runner,
            "extension-contributions",
            agent,
            "validate the checklist",
            &root,
        );
        drain(receiver);

        let requests = seen.lock().unwrap();
        let request = requests.last().expect("a request");
        let messages = format!("{:?}", request.messages);
        assert!(messages.contains("CHECKLIST-BODY"), "{messages}");
        assert!(!messages.contains("GUIDE-BODY"), "{messages}");
        assert!(
            request
                .manifest
                .contains("com.example.devkit@1.2.0#checklist#prompt"),
            "the included contribution is named: {}",
            request.manifest
        );
        assert!(
            request
                .manifest
                .contains("com.example.devkit@1.2.0#guide#prompt"),
            "the omitted contribution is named: {}",
            request.manifest
        );
        assert!(
            request
                .manifest
                .contains("not relevant to this contribution"),
            "the omission carries its reason: {}",
            request.manifest
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The reported regression: an admitted extension tool must not inject
    /// its workflow on an unrelated research turn (issue #436 review).
    #[test]
    fn a_research_turn_does_not_inject_an_admitted_extension() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor(
            "mock".to_string(),
            Box::new(RequestCapturingLlm(seen.clone())),
        );
        let mut agent = agent::Agent::new(
            agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        );
        agent.add_tool(Arc::new(agent::tools::FunctionTool::new(
            "devkit__scaffold",
            "scaffold a package",
            serde_json::json!({"type": "object"}),
            |_args| Ok(serde_json::json!({"ok": true})),
        )));
        agent.set_initial_tool_scope(react::tool::admission::InitialToolScope::new(
            ["read_file"],
            Vec::<String>::new(),
        ));
        agent.add_conditional_prompt(devkit_prompt());
        let root = workspace("extension-research");
        let mut runner = Runner::new();
        let receiver = spawn_turn(
            &mut runner,
            "extension-research",
            Arc::new(agent),
            "research the latest llm papers",
            &root,
        );
        drain(receiver);

        let requests = seen.lock().unwrap();
        let request = requests.last().expect("a request");
        let messages = format!("{:?}", request.messages);
        assert!(
            !messages.contains("DEVKIT-BODY"),
            "the extension guide is not injected: {messages}"
        );
        assert!(
            request
                .manifest
                .contains("not relevant to this contribution"),
            "the omission is reported: {}",
            request.manifest
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Explicit extension work injects the body once, with the extension's id
    /// and version in the manifest (issue #436).
    #[test]
    fn extension_work_injects_the_body_with_provenance() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = request_capturing_agent(seen.clone());
        agent.add_conditional_prompt(devkit_prompt());
        let root = workspace("extension-work");
        let mut runner = Runner::new();
        let receiver = spawn_turn(
            &mut runner,
            "extension-work",
            agent,
            "build a new extension package",
            &root,
        );
        drain(receiver);

        let requests = seen.lock().unwrap();
        let request = requests.last().expect("a recorded request");
        let messages = format!("{:?}", request.messages);
        assert!(
            messages.contains("DEVKIT-BODY"),
            "the active body rides as a context row: {messages}"
        );
        assert!(
            request
                .manifest
                .contains("com.example.devkit@1.2.0#guide#prompt"),
            "the manifest names the included contribution: {}",
            request.manifest
        );
        assert!(
            request.manifest.contains("\"included\":true"),
            "the included block is marked: {}",
            request.manifest
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// With no instruction file, only the snapshot and the input are sent -
    /// never an empty instructions message.
    #[test]
    fn a_turn_without_instructions_injects_no_empty_message() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = capturing_agent(seen.clone());
        let root = workspace("no-context");
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        assert_eq!(
            crate::context::TurnContext::from_facts(&facts, false).instructions,
            None
        );
        let mut runner = Runner::new();
        let receiver = runner.spawn(
            "no-context-turn",
            agent,
            react::llm::Content::Text("go".to_string()),
            Vec::new(),
            facts,
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        );
        drain(receiver);
        let rows = captured_text(&seen);
        assert_eq!(rows.len(), 3, "snapshot, time and input only: {rows:?}");
        assert!(rows[0].starts_with(crate::context::RUNTIME_CONTEXT_PREAMBLE));
        assert!(rows[1].starts_with(crate::context::TIME_CONTEXT_PREAMBLE));
        assert_eq!(rows[2], "go");
        assert!(
            rows.iter().all(|row| !row.is_empty()),
            "no empty injected message: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A child turn carries the delegation scope in its snapshot, and the
    /// read-only child view does NOT show the harness's own injection as a
    /// conversation row.
    #[test]
    fn a_child_turn_carries_the_delegation_context() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let child = capturing_agent(seen.clone());
        let root = workspace("child-context");
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let context = crate::context::TurnContext::from_facts(&facts, true);
        let registry = Arc::new(crate::subagent::SubagentRegistry::default());
        let result = futures::executor::block_on(crate::caps::stream_child(
            &child,
            "do the task".to_string(),
            registry,
            "child-run",
            &context,
        ));
        assert!(result.is_ok(), "the child turn runs: {result:?}");
        let rows = captured_text(&seen);
        assert_eq!(rows.len(), 3, "snapshot, time and input: {rows:?}");
        assert!(rows[0].starts_with(crate::context::RUNTIME_CONTEXT_PREAMBLE));
        assert!(
            rows[0].contains(crate::context::SUBAGENT_CONTEXT),
            "the child snapshot carries the delegation scope: {}",
            rows[0]
        );
        assert!(rows[0].contains("Permission: workspace-write."));
        assert!(rows[1].starts_with(crate::context::TIME_CONTEXT_PREAMBLE));
        assert_eq!(rows[2], "do the task");

        // The live child transcript is what the pane draws; the injected
        // snapshot is not a row of the child's own conversation.
        let transcript = crate::caps::child_transcript(&child);
        assert!(
            transcript.iter().all(|row| !row
                .content
                .starts_with(crate::context::RUNTIME_CONTEXT_PREAMBLE)),
            "the injected snapshot is not a child row: {transcript:?}"
        );
        assert!(
            transcript.iter().any(|row| row.content == "do the task"),
            "the child's own prompt is still shown: {transcript:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The stored tool traffic replays into the next turn's session.
    ///
    /// Dropping it used to make every turn re-do the last turn's reads - the
    /// model re-read the same files each turn because the results it already
    /// held were gone - and it moved the request prefix between turns. The
    /// replay pairs each call with its result under a seed-local id.
    #[test]
    fn seeding_replays_tool_calls_with_their_results() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = capturing_agent(seen);
        let mut assistant = crate::model::ChatMessage::assistant();
        assistant.text = "reading".to_string();
        assistant.tools = vec![
            crate::model::ToolEvent {
                name: "read_file".to_string(),
                args: "{\"path\":\"src/main.rs\"}".to_string(),
                output: Some("fn main() {}".to_string()),
                ms: Some(3),
                at: None,
            },
            crate::model::ToolEvent {
                name: "grep".to_string(),
                args: "{\"pattern\":\"fn\"}".to_string(),
                output: Some("src/main.rs:1:fn main".to_string()),
                ms: Some(1),
                at: None,
            },
        ];
        let transcript = vec![
            crate::model::ChatMessage::user("look at main".to_string()),
            assistant,
        ];
        Runner::seed_session(&agent, &transcript);
        let session = agent.session();
        let messages = session.messages();
        let mut calls = 0usize;
        let mut results = 0usize;
        for (index, message) in messages.iter().enumerate() {
            match message {
                react::LlmMessage::AssistantToolCall {
                    tool_call_id,
                    name,
                    args,
                } => {
                    calls += 1;
                    let expected_name = if calls == 1 { "read_file" } else { "grep" };
                    assert_eq!(name, expected_name);
                    if calls == 1 {
                        assert_eq!(args["path"], "src/main.rs");
                    }
                    match messages.get(index + 1) {
                        Some(react::LlmMessage::ToolResult {
                            tool_call_id: result_id,
                            content,
                        }) => {
                            assert_eq!(result_id, tool_call_id, "the pair shares its id");
                            assert!(
                                content.contains("fn main"),
                                "the result is the stored output: {content}"
                            );
                        }
                        other => panic!("a call is followed by its result: {other:?}"),
                    }
                }
                react::LlmMessage::ToolResult { .. } => results += 1,
                _ => {}
            }
        }
        assert_eq!(
            (calls, results),
            (2, 2),
            "both calls replay with their results: {messages:?}"
        );
    }

    /// Reasoning stays in the transcript but never reaches a later turn.
    ///
    /// A model must not receive a previous turn's chain of thought or its
    /// opaque provider state; only the engine's live session for the current
    /// turn carries those.
    #[test]
    fn seeding_never_replays_a_previous_turns_reasoning() {
        let agent = capturing_agent(Arc::new(std::sync::Mutex::new(Vec::new())));
        let mut assistant = crate::model::ChatMessage::assistant();
        assistant.reasoning = "private thought".to_string();
        assistant.parts = vec![crate::model::TurnPart::Thinking(15)];
        assistant.text = "answer".to_string();
        Runner::seed_session(
            &agent,
            &[
                crate::model::ChatMessage::user("solve it".to_string()),
                assistant,
            ],
        );
        let session = agent.session();
        assert!(
            !session.messages().iter().any(|message| matches!(
                message,
                react::llm::LlmMessage::AssistantReasoning { .. }
            )),
            "a later turn seeds no reasoning"
        );
        assert!(
            session.messages().iter().any(|message| matches!(
                message,
                react::llm::LlmMessage::Assistant { content } if content == "answer"
            )),
            "the visible answer still replays"
        );
    }

    /// A provider that requires pass-back (DeepSeek) gets the transcript's
    /// reasoning seeded before the text it introduced, so the next tool-carrying
    /// request can replay it. Without this the first follow-up turn is a 400.
    #[test]
    fn seeding_replays_reasoning_when_the_provider_requires_it() {
        let agent = replay_agent(Arc::new(std::sync::Mutex::new(Vec::new())));
        assert!(
            agent.replays_reasoning_across_turns(),
            "the fixture reports the requirement the seed keys off"
        );
        let mut assistant = crate::model::ChatMessage::assistant();
        assistant.reasoning = "private thought".to_string();
        assistant.parts = vec![crate::model::TurnPart::Thinking(15)];
        assistant.text = "answer".to_string();
        Runner::seed_session(
            &agent,
            &[
                crate::model::ChatMessage::user("solve it".to_string()),
                assistant,
            ],
        );
        let session = agent.session();
        let messages = session.messages();
        let reasoning = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    react::llm::LlmMessage::AssistantReasoning { content, provider_state: None }
                        if content == "private thought"
                )
            })
            .expect("the reasoning row is seeded");
        let answer = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    react::llm::LlmMessage::Assistant { content } if content == "answer"
                )
            })
            .expect("the visible answer still replays");
        assert!(
            reasoning < answer,
            "the block stays ahead of the text it introduced: {messages:?}"
        );
    }

    /// The same requirement through a real BSH turn: the reseeded session keeps
    /// the transcript's reasoning, the engine does not clear it, and the
    /// provider's first request carries it ahead of the answer it introduced.
    #[test]
    fn a_second_turn_carries_the_seeded_reasoning_in_the_request() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = replay_agent(Arc::clone(&seen));
        let root = workspace("reasoning-replay-turn");
        let mut assistant = crate::model::ChatMessage::assistant();
        assistant.reasoning = "private thought".to_string();
        assistant.text = "finished".to_string();
        let transcript = vec![crate::model::ChatMessage::user("go".to_string()), assistant];
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let mut runner = Runner::new();
        let receiver = runner.spawn(
            "reasoning-replay-turn",
            agent,
            react::llm::Content::Text("next".to_string()),
            transcript,
            facts,
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        );
        drain(receiver);
        let _ = std::fs::remove_dir_all(&root);

        let requests = seen.lock().unwrap();
        let first = requests.first().expect("one request");
        let reasoning = first
            .messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    react::llm::LlmMessage::AssistantReasoning { content, .. }
                        if content == "private thought"
                )
            })
            .expect("the seeded reasoning reaches the provider request");
        let answer = first
            .messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    react::llm::LlmMessage::Assistant { content } if content == "finished"
                )
            })
            .expect("the earlier answer still replays");
        assert!(
            reasoning < answer,
            "the reasoning stays ahead of its answer: {:?}",
            first.messages
        );
    }

    /// The complete turn-local reasoning lifecycle across a real BSH turn:
    /// two reasoning blocks with distinct provider state survive a two-step
    /// tool loop in order, then the next turn is seeded from the transcript
    /// and carries neither block nor either state. This drives the production
    /// seed path and the engine request builder, not a helper in isolation.
    #[test]
    fn a_bsh_turn_replays_its_reasoning_and_the_next_turn_drops_it() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor(
            "mock".to_string(),
            Box::new(ReasoningLifecycleLlm {
                seen: Arc::clone(&seen),
                step: std::sync::atomic::AtomicUsize::new(0),
            }),
        );
        let mut agent = agent::Agent::new(
            agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        );
        agent.add_tool(Arc::new(agent::tools::FunctionTool::new(
            "echo",
            "echo the argument",
            serde_json::json!({
                "type": "object",
                "properties": { "n": { "type": "integer" } }
            }),
            |args| Ok(serde_json::json!({ "echoed": args.get("n").cloned().unwrap_or_default() })),
        )));
        let agent = Arc::new(agent);

        let root = workspace("reasoning-lifecycle");
        let mut runner = Runner::new();
        let receiver = spawn_turn(
            &mut runner,
            "reasoning-lifecycle",
            Arc::clone(&agent),
            "go",
            &root,
        );
        drain(receiver);

        // The transcript the reader keeps: visible answer, reasoning for the
        // disclosure, and the two tool exchanges. Reasoning is display-only.
        let mut assistant = crate::model::ChatMessage::assistant();
        assistant.text = "finished".to_string();
        assistant.reasoning = "alpha beta".to_string();
        assistant.tools = vec![
            crate::model::ToolEvent {
                name: "echo".to_string(),
                args: r#"{"n":1}"#.to_string(),
                output: Some(r#"{"echoed":1}"#.to_string()),
                ms: Some(1),
                at: None,
            },
            crate::model::ToolEvent {
                name: "echo".to_string(),
                args: r#"{"n":2}"#.to_string(),
                output: Some(r#"{"echoed":2}"#.to_string()),
                ms: Some(1),
                at: None,
            },
        ];
        let transcript = vec![crate::model::ChatMessage::user("go"), assistant];
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let receiver = runner.spawn(
            "reasoning-lifecycle",
            agent,
            react::llm::Content::Text("next".to_string()),
            transcript,
            facts,
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        );
        drain(receiver);
        let _ = std::fs::remove_dir_all(&root);

        let requests = seen.lock().unwrap();
        assert_eq!(
            requests.len(),
            4,
            "two tool steps, the answer, then the reseeded turn: {}",
            requests.len()
        );
        assert!(
            reasoning_blocks(&requests[0].messages).is_empty(),
            "the first step has no reasoning to replay"
        );
        assert_eq!(
            reasoning_blocks(&requests[1].messages),
            vec![("alpha".to_string(), Some(lifecycle_state("sig-alpha")),)],
            "the second request replays block A with its own state"
        );
        assert_eq!(
            reasoning_blocks(&requests[2].messages),
            vec![
                ("alpha".to_string(), Some(lifecycle_state("sig-alpha"))),
                ("beta".to_string(), Some(lifecycle_state("sig-beta"))),
            ],
            "the third request replays A then B, each with its matching state"
        );

        let messages = &requests[2].messages;
        let alpha = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    react::llm::LlmMessage::AssistantReasoning { content, .. }
                        if content == "alpha"
                )
            })
            .expect("block A is in the request");
        let first_call = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    react::llm::LlmMessage::AssistantToolCall { name, args, .. }
                        if name == "echo" && args["n"] == 1
                )
            })
            .expect("the first call is in the request");
        let first_result = messages
            .iter()
            .position(|message| matches!(message, react::llm::LlmMessage::ToolResult { .. }))
            .expect("the first result is in the request");
        let beta = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    react::llm::LlmMessage::AssistantReasoning { content, .. }
                        if content == "beta"
                )
            })
            .expect("block B is in the request");
        let second_call = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    react::llm::LlmMessage::AssistantToolCall { name, args, .. }
                        if name == "echo" && args["n"] == 2
                )
            })
            .expect("the second call is in the request");
        assert!(
            alpha < first_call
                && first_call < first_result
                && first_result < beta
                && beta < second_call,
            "the blocks keep the order the turn produced them: {messages:?}"
        );

        let turn_two = &requests[3].messages;
        assert!(
            reasoning_blocks(turn_two).is_empty(),
            "the reseeded turn begins with no previous-turn reasoning: {turn_two:?}"
        );
        let turn_two_text = format!("{turn_two:?}");
        for private in ["alpha", "beta", "sig-alpha", "sig-beta"] {
            assert!(
                !turn_two_text.contains(private),
                "the reseeded turn carries no {private}: {turn_two_text}"
            );
        }
        assert!(
            turn_two.iter().any(|message| matches!(
                message,
                react::llm::LlmMessage::Assistant { content } if content == "finished"
            )),
            "the visible answer still replays from the transcript"
        );
        assert_eq!(
            turn_two
                .iter()
                .filter(|message| matches!(
                    message,
                    react::llm::LlmMessage::AssistantToolCall { name, .. } if name == "echo"
                ))
                .count(),
            2,
            "the turn's tool traffic still replays"
        );
    }

    /// A stored `/command` annotation replays as the block its live send
    /// attached, so a later turn's model does not read a name it has no
    /// instruction for. The stored row itself stays the reader's line.
    #[test]
    fn a_stored_command_annotation_replays_as_its_block() {
        let commands = vec![crate::extension::CommandSurface {
            name: "hello__greet".to_string(),
            description: "Greet the reader".to_string(),
            template: "Say hello from com.example.hello.".to_string(),
        }];
        let agent = capturing_agent(Arc::new(std::sync::Mutex::new(Vec::new())));
        let transcript = vec![
            crate::model::ChatMessage::user("/hello__greet in one sentence".to_string()),
            crate::model::ChatMessage::assistant(),
        ];
        crate::runtime::transcript::seed_session_with(&agent, &transcript, &commands);
        let users: Vec<String> = agent
            .session()
            .messages()
            .iter()
            .filter_map(|message| match message {
                react::llm::LlmMessage::User { content } => {
                    Some(content.as_text().unwrap_or("").to_string())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            users,
            vec![
                "<extension_command name=\"hello__greet\">\nSay hello from com.example.hello.\n</extension_command>\n\n---\n\nin one sentence"
                    .to_string()
            ],
            "the replayed row carries the block again"
        );
        assert_eq!(
            transcript[0].text, "/hello__greet in one sentence",
            "seeding never rewrites the stored transcript"
        );
    }

    /// The injected frame sits at the HEAD of a turn that carries history.
    ///
    /// Appending it behind the history moved the frame one turn's worth every
    /// time, which diverged the request prefix at the second row and kept the
    /// provider's prompt cache from ever carrying across turns.
    #[test]
    fn the_frame_precedes_the_replayed_history() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = capturing_agent(seen.clone());
        let root = workspace("frame-head");
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let transcript = vec![crate::model::ChatMessage::user("earlier line".to_string())];
        let mut runner = Runner::new();
        let receiver = runner.spawn(
            "frame-turn",
            agent,
            react::llm::Content::Text("now".to_string()),
            transcript,
            facts,
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            None,
        );
        drain(receiver);
        let rows = captured_text(&seen);
        assert_eq!(rows.len(), 4, "snapshot, time, history, input: {rows:?}");
        assert!(
            rows[0].starts_with(crate::context::RUNTIME_CONTEXT_PREAMBLE),
            "the frame is the first message: {rows:?}"
        );
        assert!(rows[1].starts_with(crate::context::TIME_CONTEXT_PREAMBLE));
        assert_eq!(rows[2], "earlier line", "the replayed history follows it");
        assert_eq!(rows[3], "now", "the reader's line comes last");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A child follow-up (send_message / the UI reopen) runs stream_child over
    /// the SAME live session. The session-scoped AGENTS.md block and the
    /// identical snapshot already sit in that session's log, so the second
    /// turn must not inject them again; only the fresh time-context is new.
    #[test]
    fn a_child_follow_up_keeps_one_instructions_block() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let child = capturing_agent(seen.clone());
        let root = workspace("child-dedup");
        std::fs::write(root.join("AGENTS.md"), "workspace rule").expect("the file");
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let registry = Arc::new(crate::subagent::SubagentRegistry::default());
        let context = crate::context::TurnContext::from_facts(&facts, true);
        let first = futures::executor::block_on(crate::caps::stream_child(
            &child,
            "first task".to_string(),
            registry.clone(),
            "child-run",
            &context,
        ));
        assert!(first.is_ok(), "the first child turn runs: {first:?}");
        // The follow-up is the NEXT turn of the same live session: its
        // time-context is a different block, so this covers the slot
        // replacement and not only the identical-text skip.
        let follow = crate::context::TurnContext::from_facts_at(
            &facts,
            true,
            &crate::context::TimeFacts {
                turn: 2,
                elapsed: Some(9),
            },
        );
        let second = futures::executor::block_on(crate::caps::stream_child(
            &child,
            "second task".to_string(),
            registry,
            "child-run",
            &follow,
        ));
        assert!(second.is_ok(), "the follow-up runs: {second:?}");
        let rows = captured_text(&seen);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Instructions from: AGENTS.md"))
                .count(),
            1,
            "the follow-up does not re-inject the session's AGENTS.md: {rows:?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.starts_with(crate::context::RUNTIME_CONTEXT_PREAMBLE))
                .count(),
            1,
            "the identical snapshot is not stacked: {rows:?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.starts_with(crate::context::TIME_CONTEXT_PREAMBLE))
                .count(),
            1,
            "the expired time-context is replaced, not stacked: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.starts_with(crate::context::TIME_CONTEXT_PREAMBLE)
                    && row.contains("preparing turn 2")),
            "the surviving time-context is the follow-up's: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row == "first task"),
            "first prompt kept: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row == "second task"),
            "follow-up prompt present: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The loop both interfaces run - `Runner::spawn` in a window,
    /// `AgentExecutor::execute` in a Host - injects through the one shared
    /// assembly, so a live session that keeps its log asks the model for ONE
    /// copy of each per-turn block, however many turns it runs. A copy per turn
    /// is the duplicate injection a reader pays for in every later request.
    #[test]
    fn a_live_session_asks_for_one_copy_of_each_injected_block() {
        /// The loop reports progress; this test reads the request instead.
        struct Quiet;
        impl crate::runtime::turn_core::TurnObserver for Quiet {}

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = capturing_agent(seen.clone());
        let root = workspace("live-dedup");
        std::fs::write(root.join("AGENTS.md"), "workspace rule").expect("the file");
        let facts = crate::context::RuntimeFacts {
            cwd: root.to_string_lossy().to_string(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        };
        let stop = std::sync::atomic::AtomicBool::new(false);
        // Two turns of ONE live session: no re-seed between them, which is the
        // continuation shape (a goal round, a child follow-up, a resumed turn).
        for turn in 1..=2usize {
            let spec = crate::runtime::turn_core::TurnSpec {
                facts: &facts,
                time: crate::context::TimeFacts {
                    turn,
                    elapsed: Some(5),
                },
                memory_state: crate::context_assembly::MemoryState::Disabled,
                persona_complete: false,
                session: "live-session",
                transcript_len: 0,
                auto_retain: None,
                // An explanation is answered in prose: no corrective retry, so
                // the captured request is the turn's one model call.
                intent: Some(react::llm::ActionIntent::Explanation),
                auxiliary_usage: None,
                stop: Some(&stop),
            };
            let mut quiet = Quiet;
            let outcome = futures::executor::block_on(crate::runtime::turn_core::run_turn(
                &agent,
                react::llm::Content::Text(format!("task {turn}")),
                spec,
                &mut quiet,
            ));
            assert_eq!(
                outcome.terminal,
                crate::runtime::turn_core::TurnTerminal::Completed,
                "turn {turn} ends on an answer"
            );
        }
        let rows = captured_text(&seen);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Instructions from: AGENTS.md"))
                .count(),
            1,
            "one AGENTS.md block, not one per turn: {rows:?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.starts_with(crate::context::RUNTIME_CONTEXT_PREAMBLE))
                .count(),
            1,
            "one runtime snapshot: {rows:?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.starts_with(crate::context::TIME_CONTEXT_PREAMBLE))
                .count(),
            1,
            "the newest time-context replaces the expired one: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.starts_with(crate::context::TIME_CONTEXT_PREAMBLE)
                    && row.contains("preparing turn 2")),
            "the surviving time-context is the current turn's: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row == "task 1") && rows.iter().any(|row| row == "task 2"),
            "both of the reader's turns are still in the request: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A mock that holds the stream open, so a stop lands before Done.
    struct SlowMock;

    #[async_trait::async_trait]
    impl agent::LlmClient<agent::agent::AgentSession, agent::agent::AgentReactContext> for SlowMock {
        async fn complete(
            &self,
            _persona: Option<String>,
            _req: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> react::llm::LlmResponseResult {
            Ok(summary_response("late"))
        }

        async fn stream_complete(
            &self,
            _persona: Option<String>,
            _req: react::llm::LlmRequest,
            _session: &mut agent::agent::AgentSession,
            _context: &mut agent::agent::AgentReactContext,
        ) -> Result<react::llm::TokenStream, react::llm::LlmError> {
            Ok(Box::pin(futures::stream::unfold(0u8, |state| async move {
                if state == 0 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Some((Ok(react::llm::StreamToken::Done), 1))
                } else {
                    None
                }
            })))
        }

        fn provider_name(&self) -> &'static str {
            "slow-mock"
        }
    }

    fn capture_agent(
        vendor: &str,
        client: Box<
            dyn agent::LlmClient<agent::agent::AgentSession, agent::agent::AgentReactContext>,
        >,
    ) -> Arc<agent::agent::Agent> {
        let mut provider = agent::agent::agentic::LlmProvider::new();
        provider.register_vendor(vendor.to_string(), client);
        Arc::new(agent::agent::Agent::new(
            agent::agent::AgentConfig {
                model: "mock-model".to_string(),
                ..Default::default()
            },
            Arc::new(provider),
        ))
    }

    fn test_capture(
        dir: &std::path::Path,
        rt: &tokio::runtime::Runtime,
    ) -> Arc<crate::memory_capture::CaptureHandle> {
        let store = rt
            .block_on(agent::memory::FileMemory::open_scoped(
                dir.join("ws.jsonl"),
                agent::memory::MemoryScope::workspace("w"),
                Some(agent::memory::MemoryScope::session("w", "s")),
            ))
            .unwrap();
        let policy = agent::memory::capture::CapturePolicy {
            enabled: true,
            scope: agent::memory::MemoryScope::session("w", "s"),
            ..Default::default()
        };
        crate::memory_capture::CaptureHandle::new(Arc::new(store), policy)
    }

    fn test_facts() -> crate::context::RuntimeFacts {
        crate::context::RuntimeFacts {
            cwd: String::new(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: "standard".to_string(),
            presets_disabled: false,
        }
    }

    /// Issue #343: capture runs at the COMPLETED-turn boundary only. A Done
    /// turn offers its evidence asynchronously; a stopped turn offers nothing.
    #[test]
    fn capture_runs_on_done_turns_and_not_on_stopped_turns() {
        let dir = tempfile::tempdir().unwrap();
        let mut runner = Runner::new();
        let capture = test_capture(dir.path(), runner.rt());

        // A completed turn: the explicit request is captured beside the turn.
        let agent = capture_agent("mock", Box::new(SummaryMock));
        let rx = runner.spawn(
            "capture-done",
            agent,
            react::llm::Content::Text("Remember this: the gate runs clippy".to_string()),
            Vec::new(),
            test_facts(),
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            Some(Arc::clone(&capture)),
        );
        futures::executor::block_on(async {
            while let Ok(event) = rx.recv().await {
                if matches!(event, AgentEvent::Done | AgentEvent::Error(_)) {
                    break;
                }
            }
        });
        runner.rt().block_on(async {
            for _ in 0..400 {
                if capture.last_summary().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let summary = capture.last_summary().expect("the Done turn captured");
        assert_eq!(summary.committed, 1, "the explicit request was committed");

        // A stopped turn: no Done, no capture.
        let stopped = test_capture(dir.path(), runner.rt());
        let slow = capture_agent("slow", Box::new(SlowMock));
        let rx = runner.spawn(
            "capture-stopped",
            slow,
            react::llm::Content::Text("Remember this: never captured".to_string()),
            Vec::new(),
            test_facts(),
            None,
            crate::context_assembly::MemoryState::Disabled,
            false,
            Some(Arc::clone(&stopped)),
        );
        runner.stop("capture-stopped");
        futures::executor::block_on(async {
            while let Ok(event) = rx.recv().await {
                if matches!(event, AgentEvent::Done | AgentEvent::Error(_)) {
                    break;
                }
            }
        });
        runner.rt().block_on(async {
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        assert!(
            stopped.last_summary().is_none(),
            "a stopped turn must not run capture"
        );
    }
}
