#![cfg(test)]
//! A tool call whose query and result repeat the previous exchange verbatim is
//! recorded once: the duplicate tells the next request nothing new.

use async_trait::async_trait;
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use react::engine::ReActEngineBuilder;
use react::llm::vendor::{ChatCompletionResponse, ChatMessage, Choice, FunctionCall, ToolCall};
use react::llm::{
    LlmClient, LlmContext, LlmError, LlmMessage, LlmRequest, LlmResponse, LlmResponseResult,
    LlmSession, StreamToken, TokenStream,
};
use react::runtime::ReActApp;
use react::tool::ToolError;
use react::tool::registry::{AsyncTool, ToolVariant};

#[derive(Default)]
struct TestApp;

impl ReActApp for TestApp {
    type Session = LlmSession;
    type Context = LlmContext;
}

/// Answers every call with the same payload and counts the calls it ran.
struct ConstantTool {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AsyncTool for ConstantTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> String {
        "Returns the same payload on every call".to_string()
    }

    async fn run(&self, _input: &Value) -> Result<Value, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(serde_json::json!({ "content": "steady" }))
    }
}

fn tool_call(call_id: &str) -> ToolCall {
    ToolCall {
        id: call_id.to_string(),
        r#type: "function".to_string(),
        function: FunctionCall {
            name: Some("read_file".to_string()),
            arguments: Some(serde_json::json!({ "path": "a.rs" }).to_string()),
        },
    }
}

/// One collected reply asking for `call_id` on the same query.
fn call_response(call_id: &str) -> LlmResponse {
    LlmResponse::OpenAI(ChatCompletionResponse {
        id: "test-repeat".to_string(),
        object: "chat.completion".to_string(),
        created: 0,
        model: "test-model".to_string(),
        choices: vec![Choice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_string(),
                content: None,
                tool_calls: Some(vec![tool_call(call_id)]),
                function_call: None,
                reasoning_content: None,
                extra: serde_json::Value::Object(serde_json::Map::new()),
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

fn final_response() -> LlmResponse {
    LlmResponse::OpenAI(ChatCompletionResponse {
        id: "test-final".to_string(),
        object: "chat.completion".to_string(),
        created: 0,
        model: "test-model".to_string(),
        choices: vec![Choice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_string(),
                content: Some("Final Answer: done".to_string()),
                tool_calls: None,
                function_call: None,
                reasoning_content: None,
                extra: serde_json::Value::Object(serde_json::Map::new()),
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

/// Answers the same query twice, each time under a fresh call id, and keeps
/// the guidance each request carried.
struct RepeatingLlm {
    queued: Mutex<Vec<LlmResponse>>,
    guidance: Arc<Mutex<Vec<Vec<String>>>>,
}

impl RepeatingLlm {
    fn new() -> Self {
        Self {
            queued: Mutex::new(vec![call_response("call-1"), call_response("call-2")]),
            guidance: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl LlmClient<LlmSession, LlmContext> for RepeatingLlm {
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
        let mut queued = self.queued.lock().expect("queue lock");
        if queued.is_empty() {
            Ok(final_response())
        } else {
            Ok(queued.remove(0))
        }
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
        "repeating"
    }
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
async fn the_same_query_and_result_is_recorded_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let llm = RepeatingLlm::new();
    let guidance = llm.guidance.clone();
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .with_tool(ToolVariant::Async(Box::new(ConstantTool {
            calls: calls.clone(),
        })))
        .max_steps(4)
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
        .expect("the turn runs");

    assert_eq!(answer, "done");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "both calls ran; only the duplicate record is dropped"
    );
    assert_eq!(
        count(&session.history),
        (1, 1),
        "the repeated query and result are recorded once"
    );
    assert!(
        matches!(
            session.history.as_slice(),
            [
                LlmMessage::User { .. },
                LlmMessage::AssistantToolCall { tool_call_id: first, .. },
                LlmMessage::ToolResult { tool_call_id: answered, .. },
                LlmMessage::Assistant { .. },
            ] if first == "call-1" && answered == "call-1"
        ),
        "the first exchange stays, its duplicate does not: {:?}",
        session.history
    );
    let guidance = guidance.lock().expect("guidance lock").clone();
    assert_eq!(guidance.len(), 3, "three requests ran");
    assert!(
        guidance[1].is_empty(),
        "the request that asked the question carried no repeat note"
    );
    assert!(
        guidance[2]
            .iter()
            .any(|purpose| purpose == "repeat-exchange"),
        "the dropped duplicate is reported to the model so it stops asking: {guidance:?}"
    );
}

/// The streamed loop records the exchange through the same guard.
struct RepeatingStreamLlm {
    step: Arc<AtomicUsize>,
}

#[async_trait]
impl LlmClient<LlmSession, LlmContext> for RepeatingStreamLlm {
    async fn complete(
        &self,
        _persona: Option<String>,
        _request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> LlmResponseResult {
        Ok(final_response())
    }

    async fn stream_complete(
        &self,
        _persona: Option<String>,
        _request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> Result<TokenStream, LlmError> {
        let step = self.step.fetch_add(1, Ordering::SeqCst);
        let tokens: Vec<Result<StreamToken, LlmError>> = if step < 2 {
            vec![
                Ok(StreamToken::ToolCall {
                    name: "read_file".into(),
                    args: serde_json::json!({ "path": "a.rs" }),
                    id: Some(format!("call-{step}")),
                }),
                Ok(StreamToken::Done),
            ]
        } else {
            vec![
                Ok(StreamToken::Text("Final Answer: done".into())),
                Ok(StreamToken::Done),
            ]
        };
        Ok(Box::pin(futures::stream::iter(tokens)))
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn provider_name(&self) -> &'static str {
        "repeating-stream"
    }
}

#[tokio::test]
async fn a_streamed_repeat_is_recorded_once() {
    use futures::StreamExt;

    let calls = Arc::new(AtomicUsize::new(0));
    let mut engine = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(RepeatingStreamLlm {
            step: Arc::new(AtomicUsize::new(0)),
        }))
        .with_tool(ToolVariant::Async(Box::new(ConstantTool {
            calls: calls.clone(),
        })))
        .max_steps(4)
        .build()
        .expect("the engine builds");

    let mut session = LlmSession::default();
    let mut context = LlmContext::default();
    {
        let stream = engine.react_stream(
            None,
            LlmRequest::new("test-model"),
            &mut session,
            &mut context,
        );
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            item.expect("the stream completes");
        }
    }

    assert_eq!(calls.load(Ordering::SeqCst), 2, "both calls ran");
    assert_eq!(
        count(&session.history),
        (1, 1),
        "the streamed duplicate is recorded once"
    );
}
