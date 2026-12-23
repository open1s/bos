//! Execution safety contract: a run cannot execute indefinitely, common loops
//! are recovered from without another LLM call, and every run leaves
//! diagnostics behind.

use async_trait::async_trait;
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use react::engine::{ReActEngineBuilder, ReactError};
use react::llm::vendor::{ChatCompletionResponse, ChatMessage, Choice, FunctionCall, ToolCall};
use react::llm::{
    LlmClient, LlmContext, LlmError, LlmMessage, LlmRequest, LlmResponse, LlmResponseResult,
    LlmSession, TokenStream,
};
use react::runtime::ReActApp;
use react::safety::{BudgetLimit, LoopKind, RunPhase, TerminationReason};
use react::tool::ToolError;
use react::tool::registry::{AsyncTool, ToolVariant};

#[derive(Default)]
struct TestApp;

impl ReActApp for TestApp {
    type Session = LlmSession;
    type Context = LlmContext;
}

/// Echoes the path it was asked for, so distinct calls yield distinct results.
struct EchoTool {
    calls: Arc<AtomicUsize>,
    payload: Mutex<String>,
}

#[async_trait]
impl AsyncTool for EchoTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> String {
        "Echoes the requested path".to_string()
    }

    async fn run(&self, input: &Value) -> Result<Value, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let path = input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(serde_json::json!({ "content": format!("{}{}", path, self.payload.lock().unwrap()) }))
    }
}

fn call_tool_response(call_id: &str, path: &str) -> LlmResponse {
    LlmResponse::OpenAI(ChatCompletionResponse {
        id: format!("test-{call_id}"),
        object: "chat.completion".to_string(),
        created: 0,
        model: "test-model".to_string(),
        choices: vec![Choice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: call_id.to_string(),
                    r#type: "function".to_string(),
                    function: FunctionCall {
                        name: Some("read_file".to_string()),
                        arguments: Some(serde_json::json!({ "path": path }).to_string()),
                    },
                }]),
                function_call: None,
                reasoning_content: None,
                extra: Value::Object(serde_json::Map::new()),
            },
            finish_reason: Some("tool_calls".to_string()),
            stop_reason: None,
            logprobs: None,
        }],
        usage: None,
        system_fingerprint: None,
        nvext: None,
    })
}

/// Counts what it was asked, and logs the purpose of every guidance note the
/// request carried.
struct ScriptedLlm {
    requests: Arc<AtomicUsize>,
    guidance: Arc<Mutex<Vec<Vec<String>>>>,
    mode: Mode,
}

enum Mode {
    /// A fresh query and call id every step, so no loop shape repeats.
    UniqueCalls,
    /// The very same call every step.
    FixedCall,
}

impl ScriptedLlm {
    fn new(mode: Mode) -> Self {
        Self {
            requests: Arc::new(AtomicUsize::new(0)),
            guidance: Arc::new(Mutex::new(Vec::new())),
            mode,
        }
    }
}

#[async_trait]
impl LlmClient<LlmSession, LlmContext> for ScriptedLlm {
    async fn complete(
        &self,
        _persona: Option<String>,
        request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> LlmResponseResult {
        self.guidance.lock().expect("guidance lock").push(
            request
                .host_guidance
                .iter()
                .map(|guidance| guidance.purpose.clone())
                .collect(),
        );
        let n = self.requests.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(match self.mode {
            Mode::UniqueCalls => call_tool_response(&format!("call-{n}"), &format!("f{n}.rs")),
            Mode::FixedCall => call_tool_response("call-1", "a.rs"),
        })
    }

    async fn stream_complete(
        &self,
        _persona: Option<String>,
        _request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> Result<TokenStream, LlmError> {
        Ok(Box::pin(futures::stream::empty()))
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn provider_name(&self) -> &'static str {
        "scripted"
    }
}

fn echo_tool(calls: &Arc<AtomicUsize>) -> ToolVariant {
    ToolVariant::Async(Box::new(EchoTool {
        calls: calls.clone(),
        payload: Mutex::new(String::new()),
    }))
}

fn count(history: &[LlmMessage]) -> (usize, usize) {
    let calls = history
        .iter()
        .filter(|message| matches!(message, LlmMessage::AssistantToolCall { .. }))
        .count();
    let results = history
        .iter()
        .filter(|message| matches!(message, LlmMessage::ToolResult { .. }))
        .count();
    (calls, results)
}

#[tokio::test]
async fn a_run_stops_at_the_model_turn_budget() {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let llm = ScriptedLlm::new(Mode::UniqueCalls);
    let requests = llm.requests.clone();
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .with_tool(echo_tool(&tool_calls))
        .max_steps(100)
        .execution_budget(
            react::safety::ExecutionBudget::default()
                .with_model_turns(3)
                .with_tool_calls(100)
                .with_recovery_attempts(10),
        )
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    let error = engine
        .react(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        )
        .await
        .expect_err("an endless tool loop cannot run indefinitely");

    assert!(
        matches!(error, ReactError::BudgetExhausted(BudgetLimit::ModelTurns)),
        "unexpected error: {error:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 3);

    let diagnostics = engine.last_diagnostics().expect("diagnostics recorded");
    assert_eq!(diagnostics.phase, RunPhase::Exhausted);
    assert_eq!(diagnostics.model_turns, 3);
    assert_eq!(diagnostics.tool_calls, 3);
    assert_eq!(
        diagnostics.termination,
        Some(TerminationReason::Budget(BudgetLimit::ModelTurns))
    );
}

#[tokio::test]
async fn a_run_stops_at_the_tool_call_budget() {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let llm = ScriptedLlm::new(Mode::UniqueCalls);
    let requests = llm.requests.clone();
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .with_tool(echo_tool(&tool_calls))
        .max_steps(100)
        .execution_budget(
            react::safety::ExecutionBudget::default()
                .with_model_turns(100)
                .with_tool_calls(2)
                .with_recovery_attempts(10),
        )
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    let error = engine
        .react(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        )
        .await
        .expect_err("the tool budget ends the run");

    assert!(
        matches!(error, ReactError::BudgetExhausted(BudgetLimit::ToolCalls)),
        "unexpected error: {error:?}"
    );
    assert_eq!(tool_calls.load(Ordering::SeqCst), 2);
    assert_eq!(requests.load(Ordering::SeqCst), 3);

    let diagnostics = engine.last_diagnostics().expect("diagnostics recorded");
    assert_eq!(diagnostics.phase, RunPhase::Exhausted);
    assert_eq!(diagnostics.tool_calls, 2);
    assert_eq!(
        diagnostics.termination,
        Some(TerminationReason::Budget(BudgetLimit::ToolCalls))
    );
}

#[tokio::test]
async fn a_repeated_tool_exchange_is_nudged_then_terminated() {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let llm = ScriptedLlm::new(Mode::FixedCall);
    let requests = llm.requests.clone();
    let guidance = llm.guidance.clone();
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .with_tool(echo_tool(&tool_calls))
        .max_steps(100)
        .execution_budget(
            react::safety::ExecutionBudget::default()
                .with_model_turns(100)
                .with_tool_calls(100)
                .with_recovery_attempts(3),
        )
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    let error = engine
        .react(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        )
        .await
        .expect_err("an unrecoverable loop ends the run");

    assert!(
        matches!(&error, ReactError::LoopDetected(signal) if signal.kind == LoopKind::RepeatedResponse
            || signal.kind == LoopKind::RepeatedExchange),
        "unexpected error: {error:?}"
    );
    assert!(
        tool_calls.load(Ordering::SeqCst) <= 3,
        "the repeated tool is not executed indefinitely: {} runs",
        tool_calls.load(Ordering::SeqCst)
    );
    assert!(
        requests.load(Ordering::SeqCst) <= 10,
        "the model is not called indefinitely: {} requests",
        requests.load(Ordering::SeqCst)
    );

    let guidance = guidance.lock().expect("guidance lock").clone();
    let purposes: Vec<&str> = guidance
        .iter()
        .flatten()
        .map(|purpose| purpose.as_str())
        .collect();
    assert!(
        purposes.contains(&"loop-nudge"),
        "the model is first nudged: {purposes:?}"
    );
    assert!(
        purposes.contains(&"loop-terminate"),
        "a closing instruction is given before termination: {purposes:?}"
    );

    let diagnostics = engine.last_diagnostics().expect("diagnostics recorded");
    assert_eq!(diagnostics.phase, RunPhase::Exhausted);
    assert_eq!(diagnostics.recovery_attempts, 3);
    assert!(!diagnostics.loops.is_empty(), "loop signals are recorded");
    assert!(
        diagnostics.tools.iter().any(|tool| tool.skipped),
        "a repeated blocked call is skipped, not executed: {:?}",
        diagnostics.tools
    );
    let (recorded_calls, recorded_results) = count(&session.history);
    assert_eq!(
        (recorded_calls, recorded_results),
        (2, 2),
        "the repeated exchange is recorded once, plus the blocked-call result"
    );
    assert!(
        session
            .history
            .iter()
            .any(|message| matches!(message, LlmMessage::ToolResult { content, .. } if content.contains("blocked_repeat"))),
        "the model is told the call was blocked: {:?}",
        session.history
    );
}

#[tokio::test]
async fn a_completed_run_reports_its_diagnostics() {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let llm = ScriptedLlm::new(Mode::UniqueCalls);
    let requests = llm.requests.clone();
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .with_tool(echo_tool(&tool_calls))
        .max_steps(100)
        .execution_budget(react::safety::ExecutionBudget::default().with_model_turns(10))
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    let _ = engine
        .react(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        )
        .await;

    let diagnostics = engine.last_diagnostics().expect("diagnostics recorded");
    assert_eq!(diagnostics.phase, RunPhase::Exhausted);
    assert_eq!(diagnostics.model_turns, 10);
    assert_eq!(requests.load(Ordering::SeqCst), 10);
    assert_eq!(diagnostics.tool_calls, 10);
}

/// Streams a fresh tool call every step, so only the budget can stop it.
struct EndlessStreamLlm {
    requests: Arc<AtomicUsize>,
}

#[async_trait]
impl LlmClient<LlmSession, LlmContext> for EndlessStreamLlm {
    async fn complete(
        &self,
        _persona: Option<String>,
        _request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> LlmResponseResult {
        Ok(call_tool_response("call-1", "a.rs"))
    }

    async fn stream_complete(
        &self,
        _persona: Option<String>,
        _request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> Result<TokenStream, LlmError> {
        let n = self.requests.fetch_add(1, Ordering::SeqCst) + 1;
        let tokens: Vec<Result<react::llm::StreamToken, LlmError>> = vec![
            Ok(react::llm::StreamToken::ToolCall {
                name: "read_file".into(),
                args: serde_json::json!({ "path": format!("f{n}.rs") }),
                id: Some(format!("call-{n}")),
            }),
            Ok(react::llm::StreamToken::Done),
        ];
        Ok(Box::pin(futures::stream::iter(tokens)))
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn provider_name(&self) -> &'static str {
        "endless-stream"
    }
}

#[tokio::test]
async fn a_streamed_run_stops_at_the_model_turn_budget() {
    use futures::StreamExt;

    let tool_calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(EndlessStreamLlm {
            requests: requests.clone(),
        }))
        .with_tool(echo_tool(&tool_calls))
        .max_steps(100)
        .execution_budget(
            react::safety::ExecutionBudget::default()
                .with_model_turns(2)
                .with_tool_calls(100)
                .with_recovery_attempts(10),
        )
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    let error = {
        let stream = engine.react_stream(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        );
        futures::pin_mut!(stream);
        let mut terminal = None;
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                terminal = Some(error);
                break;
            }
        }
        terminal.expect("the stream fails on the turn budget")
    };

    assert!(
        matches!(error, ReactError::BudgetExhausted(BudgetLimit::ModelTurns)),
        "unexpected error: {error:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 2);

    let diagnostics = engine.last_diagnostics().expect("diagnostics recorded");
    assert_eq!(diagnostics.phase, RunPhase::Exhausted);
    assert_eq!(diagnostics.model_turns, 2);
    assert_eq!(
        diagnostics.termination,
        Some(TerminationReason::Budget(BudgetLimit::ModelTurns))
    );
}

/// A provider-neutral scripted client that answers with the Responses API
/// shape, one fresh function call per request.
struct ResponsesLoopLlm {
    requests: Arc<AtomicUsize>,
}

#[async_trait]
impl LlmClient<LlmSession, LlmContext> for ResponsesLoopLlm {
    async fn complete(
        &self,
        _persona: Option<String>,
        _request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> LlmResponseResult {
        use react::llm::vendor::{ResponsesItem, ResponsesResponse};
        let n = self.requests.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(LlmResponse::Responses(ResponsesResponse {
            id: format!("resp-{n}"),
            object: "response".to_string(),
            created_at: 0,
            status: "completed".to_string(),
            model: "test-model".to_string(),
            output: vec![ResponsesItem::FunctionCall {
                id: format!("fc-{n}"),
                call_id: format!("call-{n}"),
                name: "read_file".to_string(),
                arguments: serde_json::json!({ "path": format!("f{n}.rs") }).to_string(),
            }],
            usage: None,
        }))
    }

    async fn stream_complete(
        &self,
        _persona: Option<String>,
        _request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> Result<TokenStream, LlmError> {
        Ok(Box::pin(futures::stream::empty()))
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn provider_name(&self) -> &'static str {
        "responses-loop"
    }
}

#[tokio::test]
async fn a_responses_run_stops_at_the_model_turn_budget() {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(ResponsesLoopLlm {
            requests: requests.clone(),
        }))
        .with_tool(echo_tool(&tool_calls))
        .max_steps(100)
        .execution_budget(
            react::safety::ExecutionBudget::default()
                .with_model_turns(2)
                .with_tool_calls(100)
                .with_recovery_attempts(10),
        )
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    let error = engine
        .react(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        )
        .await
        .expect_err("the Responses provider path is also budgeted");

    assert!(
        matches!(error, ReactError::BudgetExhausted(BudgetLimit::ModelTurns)),
        "unexpected error: {error:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(tool_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn compaction_does_not_reset_the_execution_budget() {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let llm = ScriptedLlm::new(Mode::UniqueCalls);
    let requests = llm.requests.clone();
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .with_tool(echo_tool(&tool_calls))
        .max_steps(100)
        .context_budget(600)
        .execution_budget(
            react::safety::ExecutionBudget::default()
                .with_model_turns(5)
                .with_tool_calls(100)
                .with_recovery_attempts(10),
        )
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    let error = engine
        .react(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        )
        .await
        .expect_err("compaction keeps the run finite");

    assert!(
        matches!(error, ReactError::BudgetExhausted(BudgetLimit::ModelTurns)),
        "unexpected error: {error:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 5);
    let diagnostics = engine.last_diagnostics().expect("diagnostics recorded");
    assert_eq!(diagnostics.model_turns, 5);
    assert_eq!(diagnostics.tool_calls, 5);
}

/// The narration loop a model falls into instead of acting: the same handful
/// of lines over and over, with no tool call and no answer anywhere in it.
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

fn answer_text() -> String {
    "The command matches one helper.".to_string()
}

fn text_response(text: &str) -> LlmResponse {
    LlmResponse::OpenAI(ChatCompletionResponse {
        id: "test-text".to_string(),
        object: "chat.completion".to_string(),
        created: 0,
        model: "test-model".to_string(),
        choices: vec![Choice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_string(),
                content: Some(text.to_string()),
                tool_calls: None,
                function_call: None,
                reasoning_content: None,
                extra: Value::Object(serde_json::Map::new()),
            },
            finish_reason: Some("stop".to_string()),
            stop_reason: None,
            logprobs: None,
        }],
        usage: None,
        system_fingerprint: None,
        nvext: None,
    })
}

/// Answers with the narration loop on the first request and with a real answer
/// on every request after that, in chunks when streaming.
struct NarrationLlm {
    requests: Arc<AtomicUsize>,
    guidance: Arc<Mutex<Vec<Vec<String>>>>,
    streaming: bool,
}

impl NarrationLlm {
    fn new(streaming: bool) -> Self {
        Self {
            requests: Arc::new(AtomicUsize::new(0)),
            guidance: Arc::new(Mutex::new(Vec::new())),
            streaming,
        }
    }

    /// The body this request is answered with.
    fn body(&self, request: &LlmRequest) -> String {
        self.guidance.lock().expect("guidance lock").push(
            request
                .host_guidance
                .iter()
                .map(|guidance| guidance.purpose.clone())
                .collect(),
        );
        if self.requests.fetch_add(1, Ordering::SeqCst) == 0 {
            narration_loop()
        } else {
            answer_text()
        }
    }
}

#[async_trait]
impl LlmClient<LlmSession, LlmContext> for NarrationLlm {
    async fn complete(
        &self,
        _persona: Option<String>,
        request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> LlmResponseResult {
        assert!(
            !self.streaming,
            "the streaming script is not asked to complete"
        );
        Ok(text_response(&self.body(&request)))
    }

    async fn stream_complete(
        &self,
        _persona: Option<String>,
        request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> Result<TokenStream, LlmError> {
        assert!(
            self.streaming,
            "the completing script is not asked to stream"
        );
        let body = self.body(&request);
        let chars: Vec<char> = body.chars().collect();
        let mut tokens: Vec<Result<react::llm::StreamToken, LlmError>> = chars
            .chunks(48)
            .map(|chunk| Ok(react::llm::StreamToken::Text(chunk.iter().collect())))
            .collect();
        tokens.push(Ok(react::llm::StreamToken::Done));
        Ok(Box::pin(futures::stream::iter(tokens)))
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn provider_name(&self) -> &'static str {
        "narration"
    }
}

#[tokio::test]
async fn a_degenerate_reply_is_never_the_answer() {
    let llm = NarrationLlm::new(false);
    let requests = llm.requests.clone();
    let guidance = llm.guidance.clone();
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .max_steps(10)
        .execution_budget(
            react::safety::ExecutionBudget::default()
                .with_model_turns(10)
                .with_tool_calls(10)
                .with_recovery_attempts(3),
        )
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    let answer = engine
        .react(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        )
        .await
        .expect("the run recovers from the narration loop");

    assert_eq!(answer, answer_text());
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "the looped reply is retried once, then answered"
    );
    assert!(
        session
            .history
            .iter()
            .all(|message| !matches!(message, LlmMessage::Assistant { content, .. } if content.contains("emitting the tool call"))),
        "the looped reply never enters the session: {:?}",
        session.history
    );
    let purposes: Vec<String> = guidance
        .lock()
        .expect("guidance lock")
        .iter()
        .flatten()
        .cloned()
        .collect();
    assert!(
        purposes.contains(&"loop-nudge".to_string()),
        "the model is told it repeated itself: {purposes:?}"
    );
    let diagnostics = engine.last_diagnostics().expect("diagnostics recorded");
    assert_eq!(diagnostics.loops[0].kind, LoopKind::Degenerate);
    assert_eq!(diagnostics.phase, RunPhase::Completed);
    assert_eq!(diagnostics.termination, Some(TerminationReason::Completed));
}

#[tokio::test]
async fn a_degenerate_stream_is_cut_off_and_never_answered() {
    use futures::StreamExt;

    let llm = NarrationLlm::new(true);
    let requests = llm.requests.clone();
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .max_steps(10)
        .execution_budget(
            react::safety::ExecutionBudget::default()
                .with_model_turns(10)
                .with_tool_calls(10)
                .with_recovery_attempts(3),
        )
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    let mut streamed = String::new();
    let mut finished = false;
    {
        let stream = engine.react_stream(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        );
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            match item.expect("the stream carries no error") {
                react::llm::StreamToken::Text(text) => streamed.push_str(&text),
                react::llm::StreamToken::Done => finished = true,
                _ => {}
            }
        }
    }

    assert!(finished, "the turn closes with a done signal");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert!(
        streamed.contains(&answer_text()),
        "the recovered answer reaches the reader: {streamed:?}"
    );
    assert!(
        streamed.len() < narration_loop().len() / 2,
        "the narration loop is cut off instead of streamed in full: {} of {} chars",
        streamed.len(),
        narration_loop().len()
    );
    let diagnostics = engine.last_diagnostics().expect("diagnostics recorded");
    assert_eq!(diagnostics.loops[0].kind, LoopKind::Degenerate);
    assert_eq!(diagnostics.phase, RunPhase::Completed);
}
