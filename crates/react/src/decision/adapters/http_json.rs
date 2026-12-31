//! Generic JSON-over-HTTP decision model adapter (`kind = "http"`).
//!
//! This adapter is provider-neutral: it POSTs the serialized
//! [`DecisionRequest`] as JSON to `url` and expects a JSON response with an
//! `output` matching the domain [`ProviderOutput`] shape (same shape Jev's
//! adapter maps to). Identity fields may be omitted and are filled from the
//! adapter configuration. Optional `Authorization: Bearer <api_key>` is sent
//! when `api_key` or `api_key_env` is configured.
//!
//! Configuration options under `[decision.provider]`:
//! - `url` (required, http/https)
//! - `api_key` or `api_key_env` (optional, mutually exclusive)
//! - `model_id`, `model_version` (optional identity)
//! - `timeout_ms` (optional positive integer, default 5000)
//! - `id` (optional provider id, default `http`)

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;

use crate::decision::config::{
    DecisionConfigError, DecisionProviderAdapter, ProviderConfig, expect_option_keys,
    optional_option_string, optional_positive_u64, required_option_string, resolve_option_api_key,
};
use crate::decision::contract::DecisionContract;
use crate::decision::provider::{
    CancelToken, DecisionProvider, ProviderCapabilities, ProviderError,
};
use crate::decision::types::{
    CURRENT_PROTOCOL_VERSION, DataClassification, DecisionError, DecisionRequest, DecisionType,
    ProviderOutput, ProviderResult, ProviderUsage,
};

/// Transport carrying one JSON POST exchange.
#[async_trait]
pub trait JsonHttpTransport: Send + Sync {
    /// POST one JSON payload and return the JSON response.
    async fn post(&self, payload: Value) -> Result<Value, ProviderError>;
}

/// Reqwest-backed HTTP transport. No connection is opened until a request runs.
pub struct ReqwestJsonTransport {
    client: reqwest::Client,
    url: String,
    api_key: Option<String>,
}

impl ReqwestJsonTransport {
    /// Build an HTTP transport for `url` with an optional bearer API key.
    pub fn new(
        url: impl Into<String>,
        api_key: Option<String>,
        timeout_ms: u64,
    ) -> Result<Self, ProviderError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .build()
            .map_err(|error| ProviderError::Internal(error.to_string()))?;
        Ok(Self {
            client,
            url: url.into(),
            api_key,
        })
    }
}

#[async_trait]
impl JsonHttpTransport for ReqwestJsonTransport {
    async fn post(&self, payload: Value) -> Result<Value, ProviderError> {
        let mut builder = self
            .client
            .post(&self.url)
            .header("content-type", "application/json")
            .json(&payload);
        if let Some(api_key) = &self.api_key {
            builder = builder.bearer_auth(api_key);
        }
        let response = builder.send().await.map_err(|error| {
            if error.is_timeout() {
                ProviderError::Timeout
            } else {
                ProviderError::Unavailable(error.to_string())
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            let reason = format!(
                "HTTP {status}: {}",
                text.chars().take(200).collect::<String>()
            );
            return Err(if status.is_server_error() || status.as_u16() == 429 {
                ProviderError::Unavailable(reason)
            } else {
                ProviderError::Protocol(reason)
            });
        }
        response
            .json::<Value>()
            .await
            .map_err(|error| ProviderError::Malformed(error.to_string()))
    }
}

/// In-memory transport for tests and fixtures.
pub struct MockJsonHttpTransport {
    responses: Mutex<VecDeque<Value>>,
    recorded: Mutex<Vec<Value>>,
}

impl MockJsonHttpTransport {
    /// Answer from the given responses (the last one repeats).
    pub fn new(responses: Vec<Value>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            recorded: Mutex::new(Vec::new()),
        }
    }

    /// Payloads the adapter sent.
    pub fn recorded(&self) -> Vec<Value> {
        self.recorded.lock().expect("recorded lock").clone()
    }
}

#[async_trait]
impl JsonHttpTransport for MockJsonHttpTransport {
    async fn post(&self, payload: Value) -> Result<Value, ProviderError> {
        self.recorded.lock().expect("recorded lock").push(payload);
        let mut responses = self.responses.lock().expect("responses lock");
        if responses.len() > 1 {
            Ok(responses.pop_front().unwrap_or(Value::Null))
        } else {
            responses
                .front()
                .cloned()
                .ok_or_else(|| ProviderError::Unavailable("no scripted response".into()))
        }
    }
}

#[derive(Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    #[serde(default)]
    cost_micros: u64,
    #[serde(default)]
    latency_ms: u64,
}

#[derive(Deserialize)]
struct WireResponse {
    #[serde(default)]
    protocol_version: Option<u16>,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    model_version: Option<String>,
    #[serde(default)]
    output: Option<Value>,
    #[serde(default)]
    claimed_confidence: Option<f64>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    abstained: bool,
    #[serde(default)]
    abstain_reason: Option<String>,
}

fn parse_response(
    payload: Value,
    provider_id: &str,
    model_id: &str,
    model_version: &str,
) -> Result<ProviderResult, ProviderError> {
    let wire: WireResponse = serde_json::from_value(payload)
        .map_err(|error| ProviderError::Malformed(error.to_string()))?;
    let protocol_version = wire.protocol_version.unwrap_or(CURRENT_PROTOCOL_VERSION);
    if protocol_version != CURRENT_PROTOCOL_VERSION {
        return Err(ProviderError::Protocol(format!(
            "unsupported protocol version {protocol_version}"
        )));
    }
    let output: ProviderOutput = match wire.output {
        Some(value) if !value.is_null() => serde_json::from_value(value)
            .map_err(|error| ProviderError::Malformed(error.to_string()))?,
        _ if wire.abstained => ProviderOutput::Choice(Default::default()),
        _ => {
            return Err(ProviderError::Malformed(
                "response has neither output nor abstained flag".into(),
            ));
        }
    };
    let usage = wire
        .usage
        .map(|usage| ProviderUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cost_micros: usage.cost_micros,
            latency_ms: usage.latency_ms,
        })
        .unwrap_or_default();
    Ok(ProviderResult {
        protocol_version,
        provider_id: wire.provider_id.unwrap_or_else(|| provider_id.to_string()),
        model_id: wire.model_id.unwrap_or_else(|| model_id.to_string()),
        model_version: wire
            .model_version
            .unwrap_or_else(|| model_version.to_string()),
        output,
        claimed_confidence: wire.claimed_confidence,
        usage,
        abstained: wire.abstained,
        abstain_reason: wire.abstain_reason,
    })
}

/// Decision provider speaking generic JSON-over-HTTP.
pub struct HttpJsonAdapter {
    id: String,
    model_id: String,
    model_version: String,
    transport: Box<dyn JsonHttpTransport>,
    capabilities: ProviderCapabilities,
}

impl HttpJsonAdapter {
    /// Build a reqwest-backed adapter. No network call happens at construction.
    pub fn http(
        id: impl Into<String>,
        url: impl Into<String>,
        api_key: Option<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        timeout_ms: u64,
    ) -> Self {
        let url = url.into();
        let transport = ReqwestJsonTransport::new(url, api_key, timeout_ms).unwrap_or_else(|_| {
            ReqwestJsonTransport {
                client: reqwest::Client::new(),
                url: "http://127.0.0.1:0/decision".to_string(),
                api_key: None,
            }
        });
        Self::with_transport(
            id,
            model_id,
            model_version,
            Box::new(transport),
            default_capabilities(),
        )
    }

    /// Build an adapter over an arbitrary transport (fixtures/tests).
    pub fn with_transport(
        id: impl Into<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        transport: Box<dyn JsonHttpTransport>,
        capabilities: ProviderCapabilities,
    ) -> Self {
        Self {
            id: id.into(),
            model_id: model_id.into(),
            model_version: model_version.into(),
            transport,
            capabilities,
        }
    }

    /// Map a response payload to a domain result (fixture helper).
    pub fn parse_wire_response(
        payload: Value,
        provider_id: &str,
        model_id: &str,
        model_version: &str,
    ) -> Result<ProviderResult, ProviderError> {
        parse_response(payload, provider_id, model_id, model_version)
    }
}

fn default_capabilities() -> ProviderCapabilities {
    ProviderCapabilities {
        decision_types: vec![
            DecisionType::Choice,
            DecisionType::Score,
            DecisionType::Binary,
        ],
        max_candidates: 128,
        supports_probabilities: true,
        supports_rank_only: true,
        max_data_classification: DataClassification::Confidential,
        estimated_latency_ms: 200,
        estimated_cost_micros: 0,
        extra_capabilities: vec!["http".into(), "remote".into()],
    }
}

#[async_trait]
impl DecisionProvider for HttpJsonAdapter {
    fn id(&self) -> &str {
        &self.id
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn model_version(&self) -> &str {
        &self.model_version
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    async fn decide(
        &self,
        request: &DecisionRequest,
        _contract: &DecisionContract,
        cancel: &CancelToken,
    ) -> Result<ProviderResult, ProviderError> {
        cancel.check()?;
        let payload = serde_json::to_value(request)
            .map_err(|error| ProviderError::Protocol(error.to_string()))?;
        let response = self.transport.post(payload).await?;
        cancel.check()?;
        parse_response(response, &self.id, &self.model_id, &self.model_version)
    }
}

/// Configuration adapter for generic JSON-over-HTTP decision models
/// (`kind = "http"`).
pub struct HttpJsonProviderAdapter;

impl HttpJsonProviderAdapter {
    fn option_id(config: &ProviderConfig) -> Result<String, DecisionConfigError> {
        Ok(optional_option_string(&config.options, "id", "provider")?
            .unwrap_or_else(|| "http".into()))
    }

    fn option_url(config: &ProviderConfig) -> Result<String, DecisionConfigError> {
        required_option_string(&config.options, "url", "provider")
    }

    fn option_model_id(config: &ProviderConfig) -> Result<String, DecisionConfigError> {
        Ok(
            optional_option_string(&config.options, "model_id", "provider")?
                .unwrap_or_else(|| "decision-model".into()),
        )
    }

    fn option_model_version(config: &ProviderConfig) -> Result<String, DecisionConfigError> {
        Ok(
            optional_option_string(&config.options, "model_version", "provider")?
                .unwrap_or_else(|| "1".into()),
        )
    }

    fn option_timeout_ms(config: &ProviderConfig) -> Result<u64, DecisionConfigError> {
        Ok(optional_positive_u64(&config.options, "timeout_ms", "provider")?.unwrap_or(5_000))
    }

    fn resolve_api_key(config: &ProviderConfig) -> Result<Option<String>, DecisionConfigError> {
        resolve_option_api_key(&config.options, "provider")
    }
}

impl DecisionProviderAdapter for HttpJsonProviderAdapter {
    fn kind(&self) -> &str {
        "http"
    }

    fn description(&self) -> &str {
        "generic JSON-over-HTTP decision model adapter"
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), DecisionConfigError> {
        expect_option_keys(
            &config.options,
            &[
                "id",
                "url",
                "api_key",
                "api_key_env",
                "model_id",
                "model_version",
                "timeout_ms",
            ],
            "provider",
        )?;
        let url = Self::option_url(config)?;
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(DecisionConfigError::InvalidField {
                field: "provider.url".into(),
                reason: "must be an http(s) URL".into(),
            });
        }
        Self::resolve_api_key(config)?;
        Self::option_model_id(config)?;
        Self::option_model_version(config)?;
        Self::option_id(config)?;
        Self::option_timeout_ms(config)?;
        Ok(())
    }

    fn create(&self, config: &ProviderConfig) -> Result<Arc<dyn DecisionProvider>, DecisionError> {
        self.validate(config)?;
        let url = Self::option_url(config)?;
        let api_key = Self::resolve_api_key(config)?;
        let model_id = Self::option_model_id(config)?;
        let model_version = Self::option_model_version(config)?;
        let timeout_ms = Self::option_timeout_ms(config)?;
        let id = Self::option_id(config)?;
        Ok(Arc::new(HttpJsonAdapter::http(
            id,
            url,
            api_key,
            model_id,
            model_version,
            timeout_ms,
        )))
    }
}
