//! Jev decision provider adapter.
//!
//! Wire types live only in this module; the domain never sees them. The wire
//! mapping follows the adapter protocol `jev-decision-v1` and is verified by
//! recorded fixtures under `crates/react/tests/fixtures/decision/`. It must be
//! re-verified against Jev's authoritative protocol documentation before
//! production use; no private Jev type is assumed.
//!
//! Binary maps 1:1 to Jev's Noul semantics: `label: true` is the positive
//! class, `label: false` the negative class, and `abstained: true` is explicit
//! abstention rather than a negative label.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::decision::config::{
    DecisionConfigError, DecisionProviderAdapter, ProviderConfig, expect_option_keys,
    optional_option_string, optional_positive_u64, required_option_string,
};
use crate::decision::contract::DecisionContract;
use crate::decision::provider::{
    CancelToken, DecisionProvider, ProviderCapabilities, ProviderError,
};
use crate::decision::types::{
    CURRENT_PROTOCOL_VERSION, DataClassification, DecisionError, DecisionRequest, DecisionType,
    ProviderOutput, ProviderResult, ProviderUsage,
};

/// Adapter wire protocol identifier.
pub const JEV_WIRE_PROTOCOL: &str = "jev-decision-v1";

/// Transport carrying one JSON wire exchange.
#[async_trait]
pub trait JevTransport: Send + Sync {
    /// Send one request payload and return the response payload.
    async fn call(&self, payload: Value) -> Result<Value, ProviderError>;
}

/// HTTP transport for a Jev-compatible endpoint.
pub struct HttpJevTransport {
    client: reqwest::Client,
    endpoint: String,
    api_key: Option<String>,
}

impl HttpJevTransport {
    /// Build an HTTP transport. No connection is opened until a request runs.
    pub fn new(
        endpoint: impl Into<String>,
        api_key: Option<String>,
        timeout_ms: u64,
    ) -> Result<Self, ProviderError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .build()
            .map_err(|error| ProviderError::Internal(error.to_string()))?;
        Ok(Self {
            client,
            endpoint: endpoint.into(),
            api_key,
        })
    }
}

#[async_trait]
impl JevTransport for HttpJevTransport {
    async fn call(&self, payload: Value) -> Result<Value, ProviderError> {
        let mut builder = self
            .client
            .post(&self.endpoint)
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

/// In-memory transport for fixture-based conformance tests.
pub struct MockJevTransport {
    responses: Mutex<VecDeque<Value>>,
    recorded: Mutex<Vec<Value>>,
}

impl MockJevTransport {
    /// Create a transport answering from the given responses (last repeats).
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
impl JevTransport for MockJevTransport {
    async fn call(&self, payload: Value) -> Result<Value, ProviderError> {
        self.recorded.lock().expect("recorded lock").push(payload);
        let mut responses = self.responses.lock().expect("responses lock");
        if responses.len() > 1 {
            Ok(responses.pop_front().unwrap_or(Value::Null))
        } else {
            Ok(responses
                .front()
                .cloned()
                .ok_or_else(|| ProviderError::Unavailable("no scripted response".into()))?)
        }
    }
}

#[derive(Serialize)]
struct WireContract {
    id: String,
    version: String,
}

#[derive(Serialize)]
struct WireCandidate {
    id: String,
    description: String,
    attributes: std::collections::BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    risk: Option<String>,
}

#[derive(Serialize)]
struct WireRequest {
    protocol: &'static str,
    request_id: String,
    contract: WireContract,
    decision_type: DecisionType,
    input: Value,
    candidates: Vec<WireCandidate>,
    context: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    deadline_ms: Option<u64>,
    budget: Value,
    data_classification: DataClassification,
    #[serde(skip_serializing_if = "Option::is_none")]
    principal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
}

/// Map a domain request to the adapter wire payload.
fn to_wire_request(request: &DecisionRequest) -> Result<Value, ProviderError> {
    let wire = WireRequest {
        protocol: JEV_WIRE_PROTOCOL,
        request_id: request.request_id.to_string(),
        contract: WireContract {
            id: request.contract.id.to_string(),
            version: request.contract.version.to_string(),
        },
        decision_type: request.decision_type,
        input: request.input.clone(),
        candidates: request
            .candidates
            .iter()
            .map(|candidate| WireCandidate {
                id: candidate.id.clone(),
                description: candidate.description.clone(),
                attributes: candidate.attributes.clone(),
                risk: candidate
                    .risk
                    .map(|risk| serde_json::to_value(risk).unwrap_or(Value::Null))
                    .and_then(|value| value.as_str().map(str::to_string)),
            })
            .collect(),
        context: serde_json::to_value(&request.context)
            .map_err(|error| ProviderError::Protocol(error.to_string()))?,
        deadline_ms: request.deadline_ms,
        budget: serde_json::to_value(&request.budget)
            .map_err(|error| ProviderError::Protocol(error.to_string()))?,
        data_classification: request.data_classification,
        principal: request.principal.clone(),
        workspace: request.workspace.clone(),
    };
    serde_json::to_value(&wire).map_err(|error| ProviderError::Protocol(error.to_string()))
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

fn from_wire_response(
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

/// Decision provider backed by a Jev-compatible endpoint.
pub struct JevAdapter {
    id: String,
    model_id: String,
    model_version: String,
    transport: Box<dyn JevTransport>,
    capabilities: ProviderCapabilities,
}

impl JevAdapter {
    /// Build an HTTP-backed adapter. No network call happens at construction.
    pub fn http(
        id: impl Into<String>,
        endpoint: impl Into<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        api_key: Option<String>,
        timeout_ms: u64,
    ) -> Self {
        let transport =
            HttpJevTransport::new(endpoint, api_key, timeout_ms).unwrap_or_else(|_error| {
                // A client build failure surfaces on the first call as unavailable.
                HttpJevTransport {
                    client: reqwest::Client::new(),
                    endpoint: "http://127.0.0.1:0/decision".to_string(),
                    api_key: None,
                }
            });
        Self::with_transport(
            id,
            model_id,
            model_version,
            Box::new(transport),
            default_jev_capabilities(),
        )
    }

    /// Build an adapter over an arbitrary transport (fixtures/tests).
    pub fn with_transport(
        id: impl Into<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        transport: Box<dyn JevTransport>,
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

    /// Map a request to its wire payload, for fixtures and diagnostics.
    pub fn wire_request(request: &DecisionRequest) -> Result<Value, ProviderError> {
        to_wire_request(request)
    }

    /// Map a wire response to the domain result, for fixtures and tests.
    pub fn wire_response(
        payload: Value,
        provider_id: &str,
        model_id: &str,
        model_version: &str,
    ) -> Result<ProviderResult, ProviderError> {
        from_wire_response(payload, provider_id, model_id, model_version)
    }
}

fn default_jev_capabilities() -> ProviderCapabilities {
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
        extra_capabilities: vec!["jev".into(), "remote".into()],
    }
}

#[async_trait]
impl DecisionProvider for JevAdapter {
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
        let payload = to_wire_request(request)?;
        let response = self.transport.call(payload).await?;
        cancel.check()?;
        from_wire_response(response, &self.id, &self.model_id, &self.model_version)
    }
}

/// Optional configuration adapter for Jev-compatible endpoints
/// (`kind = "jev"`). Hosts opt in by registering it on a
/// [`crate::decision::config::DecisionProviderRegistry`]; the core runtime
/// never assumes Jev.
pub struct JevProviderAdapter;

impl JevProviderAdapter {
    /// Provider id (optional, defaults to `jev`).
    fn option_id(config: &ProviderConfig) -> Result<String, DecisionConfigError> {
        Ok(optional_option_string(&config.options, "id", "provider")?
            .unwrap_or_else(|| "jev".into()))
    }

    fn option_model_id(config: &ProviderConfig) -> Result<String, DecisionConfigError> {
        required_option_string(&config.options, "model_id", "provider")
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
}

impl DecisionProviderAdapter for JevProviderAdapter {
    fn kind(&self) -> &str {
        "jev"
    }

    fn description(&self) -> &str {
        "Jev decision provider adapter (optional protocol plugin)"
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), DecisionConfigError> {
        expect_option_keys(
            &config.options,
            &[
                "id",
                "endpoint",
                "model_id",
                "model_version",
                "api_key",
                "timeout_ms",
            ],
            "provider",
        )?;
        let endpoint = required_option_string(&config.options, "endpoint", "provider")?;
        if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
            return Err(DecisionConfigError::InvalidField {
                field: "provider.endpoint".into(),
                reason: "must be an http(s) URL".into(),
            });
        }
        Self::option_model_id(config)?;
        Self::option_model_version(config)?;
        optional_option_string(&config.options, "api_key", "provider")?;
        Self::option_id(config)?;
        Self::option_timeout_ms(config)?;
        Ok(())
    }

    fn create(&self, config: &ProviderConfig) -> Result<Arc<dyn DecisionProvider>, DecisionError> {
        self.validate(config)?;
        let endpoint = required_option_string(&config.options, "endpoint", "provider")?;
        let model_id = Self::option_model_id(config)?;
        let model_version = Self::option_model_version(config)?;
        let api_key = optional_option_string(&config.options, "api_key", "provider")?;
        let timeout_ms = Self::option_timeout_ms(config)?;
        let id = Self::option_id(config)?;
        Ok(Arc::new(JevAdapter::http(
            id,
            endpoint,
            model_id,
            model_version,
            api_key,
            timeout_ms,
        )))
    }
}
