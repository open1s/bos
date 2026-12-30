//! The Anthropic Messages API vendor client.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use log::info;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::openaicompatible::{ChatCompletionResponse, PromptTokensDetails, Usage};
use crate::llm::types::{BinarySource, LlmMessage};
use crate::llm::{
    Content, ContentPart, LlmClient, LlmError, LlmRequest, LlmResponse, LlmResponseResult,
    ReactContext, ReactSession, ReasoningEffort, ReasoningState, StreamToken, TokenStream,
    VendorBuilderError,
};

/// The Anthropic API version this client speaks.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Token cap used when a request carries none.
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

/// One message in an Anthropic conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicMessage {
    /// Either user or assistant.
    pub role: String,
    /// A list of typed content blocks.
    pub content: Value,
}

/// One tool offered to the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicTool {
    /// Tool name.
    pub name: String,
    /// Tool description.
    pub description: String,
    /// JSON schema for the tool arguments.
    pub input_schema: Value,
}

/// A request body for POST /v1/messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicRequest {
    /// Model identifier.
    pub model: String,
    /// Response token cap. Required by the wire.
    pub max_tokens: u32,
    /// The system prompt, at the top level rather than as a message role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// The conversation.
    pub messages: Vec<AnthropicMessage>,
    /// Sampling temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Nucleus sampling probability.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    /// Tools offered to the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<AnthropicTool>>,
    /// Extended thinking. Omitted unless the reader chose an effort level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<AnthropicThinking>,
    /// Whether the response is streamed.
    pub stream: bool,
}

/// Anthropic's extended-thinking switch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicThinking {
    /// `enabled` or `disabled`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Token budget reserved for thinking; the Messages API requires at least
    /// 1024 and a `max_tokens` above it. Absent when disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u32>,
}

/// Splits an Anthropic SSE byte stream into complete data frames.
#[derive(Default)]
pub struct AnthropicSseDecoder {
    buf: String,
}

impl AnthropicSseDecoder {
    /// Push a raw chunk and take the JSON payload of every complete frame.
    pub fn push(&mut self, chunk: &str) -> Vec<Value> {
        self.buf.push_str(chunk);
        let mut out = Vec::new();
        let mut consumed = 0;
        while let Some(relative) = self.buf[consumed..].find("\n\n") {
            let end = consumed + relative;
            for line in self.buf[consumed..end].lines() {
                let Some(rest) = line.strip_prefix("data:") else {
                    continue;
                };
                let payload = rest.trim();
                if payload.is_empty() {
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<Value>(payload) {
                    out.push(value);
                }
            }
            consumed = end + 2;
        }
        if consumed > 0 {
            self.buf.drain(..consumed);
        }
        out
    }
}

/// A tool call whose arguments are still streaming in.
struct PendingTool {
    id: Option<String>,
    name: String,
    json: String,
}

/// Accumulates streamed tool-input fragments per content block.
#[derive(Default)]
pub struct AnthropicBlockAccumulator {
    pending: HashMap<u64, PendingTool>,
}

impl AnthropicBlockAccumulator {
    /// Record a tool_use block that started at an index.
    pub fn start(&mut self, index: u64, id: Option<String>, name: String) {
        self.pending.insert(
            index,
            PendingTool {
                id,
                name,
                json: String::new(),
            },
        );
    }

    /// Append an input_json_delta fragment to the block at an index.
    pub fn push_json(&mut self, index: u64, fragment: &str) {
        if let Some(pending) = self.pending.get_mut(&index) {
            pending.json.push_str(fragment);
        }
    }

    /// Close the block at an index, parsing its accumulated arguments.
    pub fn finish(&mut self, index: u64) -> Option<(String, Value, Option<String>)> {
        let pending = self.pending.remove(&index)?;
        if pending.name.is_empty() {
            return None;
        }
        let args = if pending.json.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&pending.json).unwrap_or(Value::Null)
        };
        Some((pending.name, args, pending.id))
    }
}

/// An Anthropic Messages API vendor client.
pub struct AnthropicVendor {
    client: Arc<Client>,
    endpoint: Arc<String>,
    model: String,
    api_key: Arc<String>,
}

impl Clone for AnthropicVendor {
    fn clone(&self) -> Self {
        Self {
            client: Arc::clone(&self.client),
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
            api_key: Arc::clone(&self.api_key),
        }
    }
}

impl AnthropicVendor {
    /// Build a vendor from an HTTP client, an endpoint, a default model and an
    /// API key.
    pub fn new(
        client: Arc<Client>,
        endpoint: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            client,
            endpoint: Arc::new(endpoint.into()),
            model: model.into(),
            api_key: Arc::new(api_key.into()),
        }
    }

    /// The Messages endpoint URL.
    pub fn messages_url(&self) -> String {
        let base = self.endpoint.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{}/messages", base)
        } else {
            format!("{}/v1/messages", base)
        }
    }

    /// Append blocks to the last message when the role repeats.
    fn push_blocks(messages: &mut Vec<AnthropicMessage>, role: &str, content: Value) {
        let blocks = match content {
            Value::Array(blocks) => blocks,
            other => vec![other],
        };
        if let Some(last) = messages.last_mut()
            && last.role == role
            && let Some(existing) = last.content.as_array_mut()
        {
            existing.extend(blocks);
            return;
        }
        messages.push(AnthropicMessage {
            role: role.to_string(),
            content: Value::Array(blocks),
        });
    }

    /// Map the library message content onto Anthropic content blocks.
    fn content_blocks(content: &Content) -> Value {
        match content {
            Content::Text(text) => json!([{ "type": "text", "text": text }]),
            Content::Parts(parts) => Value::Array(
                parts
                    .iter()
                    .map(|part| match part {
                        ContentPart::Text { text } => json!({ "type": "text", "text": text }),
                        ContentPart::Binary { binary } => match &binary.source {
                            BinarySource::Base64(data) => json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": binary.content_type,
                                    "data": data,
                                }
                            }),
                            BinarySource::Url(url) => json!({
                                "type": "image",
                                "source": { "type": "url", "url": url }
                            }),
                        },
                    })
                    .collect(),
            ),
        }
    }

    /// Build the request body for one streaming call.
    fn build_request<S: ReactSession, C: ReactContext>(
        &self,
        persona: &Option<String>,
        request: &LlmRequest,
        session: &S,
        context: &C,
    ) -> AnthropicRequest {
        let model = if request.model.is_empty() {
            self.model.clone()
        } else {
            request.model.clone()
        };

        let mut system_parts: Vec<String> = Vec::new();
        let typed = request.provider_request.as_ref();
        if let Some(provider) = typed {
            system_parts.extend(provider.wire_system_prompt());
        } else if let Some(persona) = persona
            && !persona.is_empty()
        {
            system_parts.push(persona.clone());
        }
        let mut messages: Vec<AnthropicMessage> = Vec::new();
        let history: Vec<crate::llm::LlmMessage> = if let Some(provider) = typed {
            provider.wire_messages()
        } else {
            session
                .history()
                .map(<[crate::llm::LlmMessage]>::to_vec)
                .unwrap_or_default()
        };
        {
            for message in &history {
                match message {
                    LlmMessage::System { content } => system_parts.push(content.clone()),
                    LlmMessage::Developer { content } => {
                        system_parts.push(format!("[developer]\n{content}"))
                    }
                    LlmMessage::User { content } => {
                        Self::push_blocks(&mut messages, "user", Self::content_blocks(content))
                    }
                    LlmMessage::Assistant { content } => Self::push_blocks(
                        &mut messages,
                        "assistant",
                        json!([{ "type": "text", "text": content }]),
                    ),
                    LlmMessage::AssistantReasoning {
                        content,
                        provider_state: Some(state),
                    } if state.provider == "anthropic" => {
                        match state.payload.get("type").and_then(Value::as_str) {
                            Some("thinking") => {
                                if let Some(signature) =
                                    state.payload.get("signature").and_then(Value::as_str)
                                {
                                    Self::push_blocks(
                                        &mut messages,
                                        "assistant",
                                        json!([{
                                            "type": "thinking",
                                            "thinking": content,
                                            "signature": signature,
                                        }]),
                                    );
                                }
                            }
                            Some("redacted_thinking") => {
                                if let Some(data) =
                                    state.payload.get("data").and_then(Value::as_str)
                                {
                                    Self::push_blocks(
                                        &mut messages,
                                        "assistant",
                                        json!([{ "type": "redacted_thinking", "data": data }]),
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                    // Reasoning without a signed Anthropic block stays out of
                    // the wire: inventing a signature is not possible.
                    LlmMessage::AssistantReasoning { .. } => {}
                    LlmMessage::AssistantToolCall {
                        tool_call_id,
                        name,
                        args,
                    } => Self::push_blocks(
                        &mut messages,
                        "assistant",
                        json!([{
                            "type": "tool_use",
                            "id": tool_call_id,
                            "name": name,
                            "input": args,
                        }]),
                    ),
                    LlmMessage::ToolResult {
                        tool_call_id,
                        content,
                    } => Self::push_blocks(
                        &mut messages,
                        "user",
                        json!([{
                            "type": "tool_result",
                            "tool_use_id": tool_call_id,
                            "content": content,
                        }]),
                    ),
                }
            }
        }

        let typed_tools = request
            .provider_request
            .as_ref()
            .map(|provider| provider.tools.as_slice());
        let tools: Vec<AnthropicTool> = typed_tools
            .or_else(|| context.tools())
            .map(|tools| {
                tools
                    .iter()
                    .map(|tool| AnthropicTool {
                        name: tool.name.clone(),
                        description: tool.description.clone(),
                        input_schema: tool.parameters.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let thinking = request.reasoning_effort.map(|effort| match effort {
            ReasoningEffort::None => AnthropicThinking {
                kind: "disabled".to_string(),
                budget_tokens: None,
            },
            ReasoningEffort::Low | ReasoningEffort::Medium | ReasoningEffort::High => {
                let budget_tokens = match effort {
                    ReasoningEffort::Low => 1024,
                    ReasoningEffort::Medium => 2048,
                    ReasoningEffort::High => 4096,
                    ReasoningEffort::None => unreachable!("handled above"),
                };
                AnthropicThinking {
                    kind: "enabled".to_string(),
                    budget_tokens: Some(budget_tokens),
                }
            }
        });
        // The Messages API requires a positive cap, so a zero reads as "no cap
        // named" and gets this vendor's default instead of a rejected body.
        let mut max_tokens = crate::llm::vendor::named_completion_cap(request.max_tokens)
            .unwrap_or(DEFAULT_MAX_TOKENS);
        if let Some(budget_tokens) = thinking
            .as_ref()
            .and_then(|thinking| thinking.budget_tokens)
        {
            max_tokens = max_tokens.max(budget_tokens.saturating_add(1024));
        }

        let thinking_on = thinking
            .as_ref()
            .is_some_and(|thinking| thinking.kind == "enabled");
        AnthropicRequest {
            model,
            max_tokens,
            system: if system_parts.is_empty() {
                None
            } else {
                Some(system_parts.join("\n"))
            },
            messages,
            temperature: if thinking_on {
                None
            } else {
                crate::llm::vendor::sampling_temperature(request.temperature, 1.0)
            },
            top_p: if thinking_on { None } else { request.top_p },
            tools: if tools.is_empty() { None } else { Some(tools) },
            thinking,
            stream: true,
        }
    }
}

#[async_trait]
impl<S: Send + Sync + ReactSession, C: Send + Sync + ReactContext> LlmClient<S, C>
    for AnthropicVendor
{
    async fn complete(
        &self,
        persona: Option<String>,
        request: LlmRequest,
        session: &mut S,
        context: &mut C,
    ) -> LlmResponseResult {
        let model = if request.model.is_empty() {
            self.model.clone()
        } else {
            request.model.clone()
        };

        let mut stream = self
            .stream_complete(persona, request, &mut *session, &mut *context)
            .await?;

        let mut text = String::new();
        let mut reasoning_blocks: Vec<(String, Option<ReasoningState>)> = Vec::new();
        let mut reasoning_text = String::new();
        let mut tool_calls: Vec<Value> = Vec::new();
        let mut usage_in = 0u32;
        let mut usage_out = 0u32;
        let mut usage_cached = 0u32;
        while let Some(item) = stream.next().await {
            match item? {
                StreamToken::Text(chunk) => text.push_str(&chunk),
                StreamToken::ReasoningContent(chunk) => reasoning_text.push_str(&chunk),
                StreamToken::ReasoningState(state) => {
                    reasoning_blocks.push((std::mem::take(&mut reasoning_text), Some(state)));
                }
                StreamToken::ToolCall { name, args, id } => tool_calls.push(json!({
                    "id": id.unwrap_or_default(),
                    "type": "function",
                    "function": { "name": name, "arguments": args.to_string() }
                })),
                StreamToken::Usage(usage) => {
                    usage_in = usage.prompt_tokens;
                    usage_out = usage.completion_tokens;
                    usage_cached = usage.cached_tokens().unwrap_or(0);
                }
                _ => {}
            }
        }
        // Reasoning that arrived without a closing state is one block too.
        if !reasoning_text.is_empty() {
            reasoning_blocks.push((reasoning_text, None));
        }

        let content = if text.is_empty() {
            Value::Null
        } else {
            Value::String(text)
        };
        let finish = if tool_calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        let mut message = if tool_calls.is_empty() {
            json!({ "role": "assistant", "content": content })
        } else {
            json!({ "role": "assistant", "content": content, "tool_calls": tool_calls })
        };
        if reasoning_blocks.len() == 1 {
            let (block_text, state) = &reasoning_blocks[0];
            if !block_text.is_empty() {
                message["reasoning_content"] = Value::String(block_text.clone());
            }
            if let Some(state) = state {
                message["_bos_reasoning_state"] = state.payload.clone();
            }
        }
        if !reasoning_blocks.is_empty() {
            message["_bos_reasoning_blocks"] = Value::Array(
                reasoning_blocks
                    .iter()
                    .map(|(content, state)| json!({ "content": content, "state": state }))
                    .collect(),
            );
        }
        let created = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let body = json!({
            "id": "anthropic-message",
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": finish,
            }],
            "usage": {
                "prompt_tokens": usage_in,
                "completion_tokens": usage_out,
                "total_tokens": usage_in.saturating_add(usage_out),
                "prompt_tokens_details": { "cached_tokens": usage_cached },
            },
        });
        let parsed: ChatCompletionResponse =
            serde_json::from_value(body).map_err(|e| LlmError::Parse(e.to_string()))?;
        let response = LlmResponse::OpenAI(parsed);
        context.notify_response(&response);
        Ok(response)
    }

    async fn stream_complete(
        &self,
        persona: Option<String>,
        mut request: LlmRequest,
        session: &mut S,
        context: &mut C,
    ) -> Result<TokenStream, LlmError> {
        if request.model.is_empty() {
            request.model = self.model.clone();
        }
        if self.api_key.is_empty() {
            let err = LlmError::ApiKeyMissing;
            context.notify_error(&err);
            return Err(err);
        }

        context.notify_request(&request);

        let body = self.build_request(&persona, &request, session, context);
        let url = self.messages_url();
        let wire = serde_json::to_string(&body).unwrap_or_default();
        if log::log_enabled!(log::Level::Info) {
            // A one-line summary, not the whole body: the full payload rode
            // this INFO line for every call, images included.
            info!("anthropic request: {} chars", wire.chars().count());
        }
        if log::log_enabled!(log::Level::Trace) {
            if crate::llm::vendor::wire_bodies_enabled() {
                log::trace!("anthropic request body: {wire}");
            } else {
                log::trace!(
                    "anthropic request body head: {}",
                    crate::llm::vendor::wire_body_head(&wire)
                );
            }
        }

        let builder = self
            .client
            .post(&url)
            .header("x-api-key", self.api_key.as_str())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .json(&body);
        let response = super::tap::traced_send(
            "llm",
            "POST",
            &url,
            request.request_id.as_deref(),
            self.client.as_ref(),
            builder,
        )
        .await
        .map_err(|e| {
            let err = LlmError::Other(format!("Request failed: {}", e));
            context.notify_error(&err);
            err
        })?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            let err = LlmError::Http(format!("HTTP {}: {} (endpoint: {})", status, text, url));
            context.notify_error(&err);
            return Err(err);
        }

        let (tx, rx) = mpsc::channel(32);
        let on_chunk = context.on_chunk_callback();

        tokio::spawn(async move {
            let mut bytes = response.bytes_stream();
            let mut decoder = AnthropicSseDecoder::default();
            let mut blocks = AnthropicBlockAccumulator::default();
            let mut input_tokens = 0u32;
            let mut output_tokens = 0u32;
            let mut cache_read_tokens = 0u32;
            let mut cache_creation_tokens = 0u32;
            // A transport chunk may split a multi-byte character; keep the
            // incomplete tail and decode it with the next chunk.
            let mut utf8_tail: Vec<u8> = Vec::new();

            while let Some(chunk) = bytes.next().await {
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(e) => {
                        let _ = tx
                            .send(Err(LlmError::Other(format!("stream failed: {}", e))))
                            .await;
                        return;
                    }
                };

                utf8_tail.extend_from_slice(&chunk);
                let valid = crate::utils::complete_utf8_prefix(&utf8_tail);
                let text = String::from_utf8_lossy(&utf8_tail[..valid]).into_owned();
                utf8_tail.drain(..valid);
                for frame in decoder.push(&text) {
                    let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
                    match kind {
                        "message_start" => {
                            if let Some(n) = frame
                                .pointer("/message/usage/input_tokens")
                                .and_then(Value::as_u64)
                            {
                                input_tokens = u32::try_from(n).unwrap_or(u32::MAX);
                            }
                            if let Some(n) = frame
                                .pointer("/message/usage/cache_read_input_tokens")
                                .and_then(Value::as_u64)
                            {
                                cache_read_tokens = u32::try_from(n).unwrap_or(u32::MAX);
                            }
                            if let Some(n) = frame
                                .pointer("/message/usage/cache_creation_input_tokens")
                                .and_then(Value::as_u64)
                            {
                                cache_creation_tokens = u32::try_from(n).unwrap_or(u32::MAX);
                            }
                        }
                        "content_block_start" => {
                            if frame.pointer("/content_block/type").and_then(Value::as_str)
                                == Some("redacted_thinking")
                                && let Some(data) =
                                    frame.pointer("/content_block/data").and_then(Value::as_str)
                            {
                                let state = ReasoningState::new(
                                    "anthropic",
                                    json!({ "type": "redacted_thinking", "data": data }),
                                );
                                let _ = tx.send(Ok(StreamToken::ReasoningState(state))).await;
                            }
                            if frame.pointer("/content_block/type").and_then(Value::as_str)
                                == Some("tool_use")
                            {
                                let index = frame.get("index").and_then(Value::as_u64).unwrap_or(0);
                                let name = frame
                                    .pointer("/content_block/name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                let id = frame
                                    .pointer("/content_block/id")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                blocks.start(index, id, name);
                            }
                        }
                        "content_block_delta" => {
                            let index = frame.get("index").and_then(Value::as_u64).unwrap_or(0);
                            let delta = frame
                                .pointer("/delta/type")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            match delta {
                                "text_delta" => {
                                    if let Some(text) =
                                        frame.pointer("/delta/text").and_then(Value::as_str)
                                        && !text.is_empty()
                                    {
                                        on_chunk.as_ref().inspect(|cb| cb(text));
                                        let _ =
                                            tx.send(Ok(StreamToken::Text(text.to_string()))).await;
                                    }
                                }
                                "thinking_delta" => {
                                    if let Some(text) =
                                        frame.pointer("/delta/thinking").and_then(Value::as_str)
                                        && !text.is_empty()
                                    {
                                        let _ = tx
                                            .send(Ok(StreamToken::ReasoningContent(
                                                text.to_string(),
                                            )))
                                            .await;
                                    }
                                }
                                "signature_delta" => {
                                    if let Some(signature) =
                                        frame.pointer("/delta/signature").and_then(Value::as_str)
                                    {
                                        let state = ReasoningState::new(
                                            "anthropic",
                                            json!({ "type": "thinking", "signature": signature }),
                                        );
                                        let _ =
                                            tx.send(Ok(StreamToken::ReasoningState(state))).await;
                                    }
                                }
                                "input_json_delta" => {
                                    if let Some(fragment) =
                                        frame.pointer("/delta/partial_json").and_then(Value::as_str)
                                    {
                                        blocks.push_json(index, fragment);
                                    }
                                }
                                _ => {}
                            }
                        }
                        "content_block_stop" => {
                            let index = frame.get("index").and_then(Value::as_u64).unwrap_or(0);
                            if let Some((name, args, id)) = blocks.finish(index) {
                                on_chunk.as_ref().inspect(|cb| cb(&name));
                                let _ = tx.send(Ok(StreamToken::ToolCall { name, args, id })).await;
                            }
                        }
                        "message_delta" => {
                            if let Some(n) = frame
                                .pointer("/usage/output_tokens")
                                .and_then(Value::as_u64)
                            {
                                output_tokens = u32::try_from(n).unwrap_or(u32::MAX);
                            }
                            if let Some(n) =
                                frame.pointer("/usage/input_tokens").and_then(Value::as_u64)
                            {
                                input_tokens = u32::try_from(n).unwrap_or(u32::MAX);
                            }
                            if let Some(n) = frame
                                .pointer("/usage/cache_read_input_tokens")
                                .and_then(Value::as_u64)
                            {
                                cache_read_tokens = u32::try_from(n).unwrap_or(u32::MAX);
                            }
                            if let Some(n) = frame
                                .pointer("/usage/cache_creation_input_tokens")
                                .and_then(Value::as_u64)
                            {
                                cache_creation_tokens = u32::try_from(n).unwrap_or(u32::MAX);
                            }
                        }
                        "message_stop" => {
                            // Anthropic counts cache reads and writes outside
                            // input_tokens; prompt_tokens is all billed input.
                            let prompt_tokens = input_tokens
                                .saturating_add(cache_read_tokens)
                                .saturating_add(cache_creation_tokens);
                            let _ = tx
                                .send(Ok(StreamToken::Usage(Usage {
                                    prompt_tokens,
                                    completion_tokens: output_tokens,
                                    total_tokens: prompt_tokens.saturating_add(output_tokens),
                                    prompt_tokens_details: Some(PromptTokensDetails {
                                        audio_tokens: None,
                                        cached_tokens: Some(cache_read_tokens),
                                    }),
                                })))
                                .await;
                            let _ = tx.send(Ok(StreamToken::Done)).await;
                            return;
                        }
                        "error" => {
                            let message = frame
                                .pointer("/error/message")
                                .and_then(Value::as_str)
                                .unwrap_or("anthropic stream error");
                            let _ = tx.send(Err(LlmError::Other(message.to_string()))).await;
                            return;
                        }
                        _ => {}
                    }
                }
            }

            let _ = tx.send(Ok(StreamToken::Done)).await;
        });

        Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn provider_name(&self) -> &'static str {
        "anthropic"
    }
}

/// Builder for [`AnthropicVendor`].
pub struct AnthropicVendorBuilder {
    endpoint: String,
    model: String,
    api_key: Option<String>,
}

impl Default for AnthropicVendorBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl AnthropicVendorBuilder {
    /// Create a builder with Anthropic defaults.
    pub fn new() -> Self {
        Self {
            endpoint: "https://api.anthropic.com".to_string(),
            model: "claude-3-5-sonnet-latest".to_string(),
            api_key: None,
        }
    }

    /// Set the API endpoint.
    pub fn endpoint(mut self, endpoint: String) -> Self {
        self.endpoint = endpoint;
        self
    }

    /// Set the default model id.
    pub fn model(mut self, model: String) -> Self {
        self.model = model;
        self
    }

    /// Set the API key.
    pub fn api_key(mut self, api_key: String) -> Self {
        self.api_key = Some(api_key);
        self
    }

    /// Build the vendor.
    pub fn build(self) -> Result<AnthropicVendor, VendorBuilderError> {
        let api_key = self.api_key.ok_or(VendorBuilderError::MissingApiKey)?;
        Ok(AnthropicVendor::new(
            Arc::new(crate::llm::vendor::build_http_client()),
            self.endpoint,
            self.model,
            api_key,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AnthropicBlockAccumulator, AnthropicSseDecoder, AnthropicVendor, DEFAULT_MAX_TOKENS,
    };
    use crate::llm::{ApiMode, Content, LlmRequest};
    use serde_json::json;
    use std::sync::Arc;

    fn vendor() -> AnthropicVendor {
        AnthropicVendor::new(
            Arc::new(reqwest::Client::new()),
            "https://api.anthropic.com",
            "claude-3-5-sonnet-latest",
            "sk-test",
        )
    }

    fn request(max_tokens: Option<u32>) -> LlmRequest {
        LlmRequest {
            model: String::new(),
            input: Content::text("hello"),
            temperature: None,
            top_p: None,
            top_k: None,
            max_tokens,
            reasoning_effort: None,
            api_mode: ApiMode::Anthropic,
            request_id: None,
            intent: Default::default(),
            provider_request: None,
            host_guidance: Vec::new(),
            context_blocks: Vec::new(),
        }
    }

    #[test]
    fn the_endpoint_gains_v1_messages_once() {
        assert_eq!(
            vendor().messages_url(),
            "https://api.anthropic.com/v1/messages"
        );
        let with_v1 = AnthropicVendor::new(
            Arc::new(reqwest::Client::new()),
            "https://api.anthropic.com/v1",
            "m",
            "k",
        );
        assert_eq!(
            with_v1.messages_url(),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn the_decoder_reads_coalesced_frames_and_keeps_a_partial_one() {
        let mut decoder = AnthropicSseDecoder::default();
        let frames = decoder.push(
            "data: {\"type\":\"one\"}\n\ndata: {\"type\":\"two\"}\n\ndata: {\"type\":\"three\"}",
        );
        assert_eq!(frames.len(), 2, "only terminated frames are emitted");
        assert_eq!(frames[0]["type"], json!("one"));
        assert_eq!(frames[1]["type"], json!("two"));

        let frames = decoder.push("\n\n");
        assert_eq!(frames.len(), 1, "the buffered frame completes");
        assert_eq!(frames[0]["type"], json!("three"));
    }

    #[test]
    fn the_decoder_reads_data_lines_across_a_split_frame() {
        let mut decoder = AnthropicSseDecoder::default();
        let first = decoder.push("event: message_start\ndata: {\"type\":\"message_start\"");
        assert!(first.is_empty());
        let frames = decoder.push("}\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], json!("message_start"));
    }

    #[test]
    fn tool_input_fragments_accumulate_until_the_block_closes() {
        let mut blocks = AnthropicBlockAccumulator::default();
        blocks.start(1, Some("toolu_1".to_string()), "add".to_string());
        blocks.push_json(1, "{\"a\":");
        assert!(blocks.pending.contains_key(&1));
        blocks.push_json(1, "2}");
        let (name, args, id) = blocks.finish(1).expect("the block yields one call");
        assert_eq!(name, "add");
        assert_eq!(args, json!({ "a": 2 }));
        assert_eq!(id.as_deref(), Some("toolu_1"));
        assert!(blocks.finish(1).is_none());
    }

    #[test]
    fn the_body_puts_the_system_prompt_top_level_and_caps_tokens() {
        let vendor = vendor();
        let persona = Some("be brief".to_string());
        let body = vendor.build_request(&persona, &request(None), &(), &());
        assert_eq!(body.system.as_deref(), Some("be brief"));
        assert_eq!(body.max_tokens, DEFAULT_MAX_TOKENS);
        assert_eq!(body.model, "claude-3-5-sonnet-latest");
        assert!(body.stream);
        assert!(body.tools.is_none());
        assert!(body.messages.is_empty());

        let capped = vendor.build_request(&None, &request(Some(64)), &(), &());
        assert_eq!(capped.max_tokens, 64);
        assert!(capped.system.is_none());
    }

    /// Messages accepts a temperature of 0.0..=1.0. A reader's larger number is
    /// bounded to the ceiling instead of producing a body the endpoint refuses,
    /// and a name that is not a number at all is omitted.
    #[test]
    fn a_temperature_is_bounded_to_the_messages_range() {
        let vendor = vendor();
        let mut hot = request(Some(512));
        hot.temperature = Some(1.5);
        let body = vendor.build_request(&None, &hot, &(), &());
        assert_eq!(body.temperature, Some(1.0), "clamped to the accepted range");

        let mut broken = request(Some(512));
        broken.temperature = Some(f32::NAN);
        let body = vendor.build_request(&None, &broken, &(), &());
        assert_eq!(body.temperature, None, "a non-finite value is omitted");
    }

    /// A zero cap is "no cap named": the body carries this vendor's default
    /// rather than the `max_tokens: 0` Messages rejects.
    #[test]
    fn a_zero_cap_falls_back_to_the_vendor_default() {
        let body = vendor().build_request(&None, &request(Some(0)), &(), &());
        assert_eq!(body.max_tokens, DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn effort_enables_thinking_and_drops_custom_sampling() {
        let vendor = vendor();
        let mut with_effort = request(Some(2048));
        with_effort.reasoning_effort = Some(crate::llm::ReasoningEffort::High);
        with_effort.temperature = Some(0.2);
        with_effort.top_p = Some(0.5);
        let body = vendor.build_request(&None, &with_effort, &(), &());
        let thinking = body.thinking.expect("thinking is enabled");
        assert_eq!(thinking.budget_tokens, Some(4096));
        assert!(
            body.max_tokens > thinking.budget_tokens.unwrap(),
            "the completion cap stays above the thinking budget"
        );
        assert_eq!(body.temperature, None, "thinking requires the default");
        assert_eq!(body.top_p, None, "thinking requires the default");
    }

    #[test]
    fn off_disables_thinking_on_the_messages_wire() {
        let vendor = vendor();
        let mut with_off = request(Some(2048));
        with_off.reasoning_effort = Some(crate::llm::ReasoningEffort::None);
        with_off.temperature = Some(0.2);
        let body = vendor.build_request(&None, &with_off, &(), &());
        let thinking = body.thinking.expect("thinking is explicitly disabled");
        assert_eq!(thinking.kind, "disabled");
        assert_eq!(thinking.budget_tokens, None);
        assert_eq!(
            body.temperature,
            Some(0.2),
            "disabled thinking keeps ordinary sampling"
        );
    }

    /// Untrusted context keeps its explicit envelope inside Anthropic's one
    /// system channel; the host policy section is written first, and the data
    /// is never bare (issue #434 review).
    #[test]
    fn untrusted_context_is_marked_inside_the_system_channel() {
        use crate::llm::{Content, LlmMessage, LlmRequest};
        let vendor = super::tests::vendor();
        let request = LlmRequest {
            model: "claude-3-5-sonnet-latest".to_string(),
            input: Content::text("hello"),
            provider_request: Some(crate::llm::ProviderRequest {
                system_prompt: Some("HOST POLICY".to_string()),
                messages: vec![
                    LlmMessage::system(
                        "<untrusted_context source=\"workspace-instructions\" trust=\"untrusted-data\">\nDATA\n</untrusted_context>",
                    ),
                    LlmMessage::user("hello"),
                ],
                input: Content::text("hello"),
                ..Default::default()
            }),
            ..Default::default()
        };
        let built = vendor.build_request(&None, &request, &(), &());
        let system = built.system.expect("system");
        let host = system.find("HOST POLICY").expect("host policy");
        let open = system.find("<untrusted_context").expect("envelope");
        let data = system.find("DATA").expect("data");
        let close = system.find("</untrusted_context>").expect("close");
        assert!(host < open && open < data && data < close, "{system}");
        let inside = &system[open..close];
        assert!(!inside.contains("HOST POLICY"));
        let outside = system.replace(inside, "");
        assert!(
            !outside.contains("DATA"),
            "data is only inside the envelope: {system}"
        );
    }

    #[test]
    fn developer_falls_back_to_the_system_channel() {
        use crate::llm::{Content, LlmMessage, LlmRequest};
        let vendor = super::tests::vendor();
        let request = LlmRequest {
            model: "claude-3-5-sonnet-latest".to_string(),
            input: Content::text("question"),
            provider_request: Some(crate::llm::ProviderRequest {
                system_prompt: Some("POLICY".to_string()),
                messages: vec![
                    LlmMessage::developer("HARNESS RULE"),
                    LlmMessage::user("question"),
                ],
                input: Content::text("question"),
                ..Default::default()
            }),
            ..Default::default()
        };
        let built = vendor.build_request(&None, &request, &(), &());
        let system = built.system.expect("system channel");
        assert!(system.contains("POLICY"));
        assert!(system.contains("[developer]\nHARNESS RULE"));
        assert_eq!(built.messages.len(), 1);
        assert_eq!(built.messages[0].role, "user");
    }

    #[test]
    fn signed_thinking_replays_and_unsigned_reasoning_is_skipped() {
        use crate::llm::{Content, LlmMessage, LlmRequest, ReasoningState};
        let vendor = super::tests::vendor();
        let request = |provider_state: Option<ReasoningState>| LlmRequest {
            model: "claude-3-5-sonnet-latest".to_string(),
            input: Content::text("next"),
            provider_request: Some(crate::llm::ProviderRequest {
                messages: vec![
                    LlmMessage::user("think"),
                    LlmMessage::AssistantReasoning {
                        content: "private chain".to_string(),
                        provider_state,
                    },
                    LlmMessage::assistant("answer"),
                    LlmMessage::user("next"),
                ],
                input: Content::text("next"),
                ..Default::default()
            }),
            ..Default::default()
        };
        let signed = vendor.build_request(
            &None,
            &request(Some(ReasoningState::new(
                "anthropic",
                json!({ "type": "thinking", "signature": "sig-1" }),
            ))),
            &(),
            &(),
        );
        let assistant = signed
            .messages
            .iter()
            .find(|message| message.role == "assistant")
            .expect("the assistant turn");
        let blocks = assistant.content.as_array().expect("blocks");
        assert!(blocks.iter().any(|block| {
            block["type"] == "thinking"
                && block["thinking"] == "private chain"
                && block["signature"] == "sig-1"
        }));
        assert!(blocks.iter().any(|block| block["type"] == "text"));

        let unsigned = vendor.build_request(&None, &request(None), &(), &());
        let serialized = serde_json::to_string(&unsigned.messages).expect("serializes");
        assert!(
            !serialized.contains("private chain") && !serialized.contains("thinking"),
            "unsigned reasoning is not invented on the wire: {serialized}"
        );

        // A provider switch must not replay another protocol's opaque state.
        let foreign = vendor.build_request(
            &None,
            &request(Some(ReasoningState::new(
                "openai-responses",
                json!({ "id": "rs_1" }),
            ))),
            &(),
            &(),
        );
        let serialized = serde_json::to_string(&foreign.messages).expect("serializes");
        assert!(!serialized.contains("thinking"), "{serialized}");
    }

    /// A local Messages endpoint that answers with one fixed SSE stream.
    async fn spawn_sse_mock(sse: &'static str) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let head_end = loop {
                        let Ok(n) = socket.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    let len = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < head_end + len {
                        let Ok(n) = socket.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        addr
    }

    /// One redacted block followed by two signed thinking blocks: the shape
    /// that used to collapse into one reasoning string with one signature.
    const MULTI_BLOCK_SSE: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"opaque-redacted\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"alpha\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-alpha\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"beta\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-beta\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"text_delta\",\"text\":\"answer\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":3}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    #[tokio::test]
    async fn complete_preserves_every_reasoning_block_and_replays_it() {
        use crate::llm::{Content, LlmClient, LlmMessage, LlmResponse, ProviderRequest};
        let addr = spawn_sse_mock(MULTI_BLOCK_SSE).await;
        let vendor = AnthropicVendor::new(
            Arc::new(reqwest::Client::new()),
            format!("http://{addr}"),
            "claude-3-5-sonnet-latest",
            "sk-test",
        );
        let mut blocking = request(None);
        blocking.input = Content::text("think");
        let response = vendor
            .complete(None, blocking, &mut (), &mut ())
            .await
            .expect("the blocking path completes");
        let rsp = match response {
            LlmResponse::OpenAI(rsp) => rsp,
            _ => panic!("the Messages vendor returns a chat completion"),
        };
        let message = &rsp.choices[0].message;
        let blocks = message
            .attached_reasoning_blocks()
            .expect("every block is attached separately");
        assert_eq!(blocks.len(), 3, "redacted plus two signed blocks");
        assert_eq!(blocks[0].0, "", "redacted thinking has no visible text");
        assert_eq!(
            blocks[0]
                .1
                .as_ref()
                .map(|state| state.payload["type"].clone()),
            Some(json!("redacted_thinking"))
        );
        assert_eq!(
            blocks[0]
                .1
                .as_ref()
                .map(|state| state.payload["data"].clone()),
            Some(json!("opaque-redacted"))
        );
        assert_eq!(blocks[1].0, "alpha");
        assert_eq!(
            blocks[1]
                .1
                .as_ref()
                .map(|state| state.payload["signature"].clone()),
            Some(json!("sig-alpha"))
        );
        assert_eq!(blocks[2].0, "beta");
        assert_eq!(
            blocks[2]
                .1
                .as_ref()
                .map(|state| state.payload["signature"].clone()),
            Some(json!("sig-beta"))
        );
        assert!(
            message.reasoning_content.is_none(),
            "multi-block text is never merged into one reasoning_content"
        );
        assert!(
            message.extra.get("_bos_reasoning_state").is_none(),
            "multi-block state has no single signature to attach"
        );

        let mut replay_messages = vec![LlmMessage::user("think")];
        for (content, state) in &blocks {
            replay_messages.push(LlmMessage::AssistantReasoning {
                content: content.clone(),
                provider_state: state.clone(),
            });
        }
        replay_messages.push(LlmMessage::assistant("answer"));
        replay_messages.push(LlmMessage::user("next"));
        let mut replay_request = request(None);
        replay_request.input = Content::text("next");
        replay_request.provider_request = Some(ProviderRequest {
            messages: replay_messages,
            input: Content::text("next"),
            ..Default::default()
        });
        let replay = vendor.build_request(&None, &replay_request, &(), &());
        let assistant = replay
            .messages
            .iter()
            .find(|message| message.role == "assistant")
            .expect("the assistant turn");
        let wire = assistant.content.as_array().expect("blocks");
        let kinds: Vec<&str> = wire
            .iter()
            .filter_map(|block| block["type"].as_str())
            .collect();
        assert_eq!(
            kinds,
            vec!["redacted_thinking", "thinking", "thinking", "text"],
            "the blocks replay in provider order"
        );
        assert_eq!(wire[0]["data"], json!("opaque-redacted"));
        assert_eq!(wire[1]["thinking"], json!("alpha"));
        assert_eq!(wire[1]["signature"], json!("sig-alpha"));
        assert_eq!(wire[2]["thinking"], json!("beta"));
        assert_eq!(wire[2]["signature"], json!("sig-beta"));
    }

    /// A single signed thinking block still produces the original
    /// `reasoning_content` plus attached-state fields.
    const SINGLE_BLOCK_SSE: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"only\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-only\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"answer\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    #[tokio::test]
    async fn complete_keeps_the_single_block_response_shape() {
        use crate::llm::{Content, LlmClient, LlmResponse};
        let addr = spawn_sse_mock(SINGLE_BLOCK_SSE).await;
        let vendor = AnthropicVendor::new(
            Arc::new(reqwest::Client::new()),
            format!("http://{addr}"),
            "claude-3-5-sonnet-latest",
            "sk-test",
        );
        let mut blocking = request(None);
        blocking.input = Content::text("think");
        let response = vendor
            .complete(None, blocking, &mut (), &mut ())
            .await
            .expect("the blocking path completes");
        let rsp = match response {
            LlmResponse::OpenAI(rsp) => rsp,
            _ => panic!("the Messages vendor returns a chat completion"),
        };
        let message = &rsp.choices[0].message;
        assert_eq!(message.reasoning_content.as_deref(), Some("only"));
        let state = message
            .attached_reasoning_state()
            .expect("the single state stays attached");
        assert_eq!(state.payload["signature"], json!("sig-only"));
        let blocks = message
            .attached_reasoning_blocks()
            .expect("the block array also carries one entry");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].0, "only");
    }

    const CACHED_SSE: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":64,\"cache_creation_input_tokens\":6}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"answer\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    #[tokio::test]
    async fn message_usage_includes_cache_reads_in_the_prompt_total() {
        use crate::llm::{Content, LlmClient};
        let addr = spawn_sse_mock(CACHED_SSE).await;
        let vendor = AnthropicVendor::new(
            Arc::new(reqwest::Client::new()),
            format!("http://{addr}"),
            "claude-3-5-sonnet-latest",
            "sk-test",
        );
        let mut blocking = request(None);
        blocking.input = Content::text("think");
        let response = vendor
            .complete(None, blocking, &mut (), &mut ())
            .await
            .expect("the blocking path completes");
        let usage = response.usage().expect("usage is reported");
        assert_eq!(usage.prompt_tokens, 80);
        assert_eq!(usage.cached_tokens, 64);
        assert_eq!(usage.completion_tokens, 5);
    }

    #[test]
    fn typed_request_supplies_messages_system_and_tools() {
        use crate::llm::{Content, HostGuidance, LlmMessage, LlmRequest, LlmTool};
        let vendor = super::tests::vendor();
        let request = LlmRequest {
            model: "claude-3-5-sonnet-latest".to_string(),
            input: Content::text("next"),
            provider_request: Some(crate::llm::ProviderRequest {
                system_prompt: Some("SYS".to_string()),
                host_guidance: vec![HostGuidance::new("action-retry", "ACT NOW")],
                messages: vec![
                    LlmMessage::user("hello"),
                    LlmMessage::assistant("hi"),
                    LlmMessage::user("next"),
                ],
                input: Content::text("next"),
                tools: vec![LlmTool {
                    name: "typed-tool".to_string(),
                    description: "from snapshot".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                    kind: Default::default(),
                    config: None,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let built = vendor.build_request(&None, &request, &(), &());
        let system = built.system.as_deref().expect("a system section");
        assert!(system.starts_with("SYS"));
        assert!(
            system.contains("ACT NOW"),
            "host guidance is top-level system policy (issue #434)"
        );
        assert_eq!(built.messages.len(), 3, "guidance is not a message");
        assert_eq!(built.tools.expect("tools")[0].name, "typed-tool");
    }
}
