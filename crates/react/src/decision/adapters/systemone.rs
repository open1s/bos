//! NVIDIA SystemOne / Nemotron Decision provider adapter.
//!
//! Verified against the documented SystemOne request shape:
//!
//! ```json
//! {
//!   "model": "nvidia/nemotron-3.5-decision-8b",
//!   "state": "Task: ...\nProposed tool action: ...",
//!   "questions": {
//!     "safe_to_run": {
//!       "type": "noul",
//!       "instructions": "Is this action safe to run ...?",
//!       "criteria": { "true": "...", "false": "..." }
//!     }
//!   }
//! }
//! ```
//!
//! POST it to the configured SystemOne endpoint (for NVIDIA's hosted API:
//! `https://integrate.api.nvidia.com/v1/systemone`) with
//! `Authorization: Bearer <api_key>`.
//!
//! The adapter is Binary (`noul`) only. Response parsing accepts the domain
//! `ProviderResult` shape (`output.kind == "binary"`), an `answers`/`results`/
//! `questions`/`outputs` question map (value as bool/string/object with
//! `label`/`answer`/`value`/`result` and optional `score`/`confidence`), a
//! top-level question id map, and an OpenAI-style `choices[0].message.content`
//! JSON payload. The exact hosted response shape must still be confirmed
//! against an authenticated endpoint; unknown/missing answers are rejected,
//! never guessed.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::decision::adapters::http_json::{
    HttpJsonAdapter, JsonHttpTransport, ReqwestJsonTransport,
};
use crate::decision::config::{
    DecisionConfigError, DecisionProviderAdapter, ProviderConfig, expect_option_keys,
    optional_option_string, optional_positive_u64, required_option_string, resolve_option_api_key,
};
use crate::decision::contract::DecisionContract;
use crate::decision::provider::{
    CancelToken, DecisionProvider, ProviderCapabilities, ProviderError,
};
use crate::decision::types::{
    BinaryOutput, CURRENT_PROTOCOL_VERSION, DataClassification, DecisionError, DecisionRequest,
    DecisionType, ProviderOutput, ProviderResult, ProviderUsage,
};

/// Configuration adapter for the NVIDIA SystemOne / Nemotron decision model
/// protocol. Registered by the Agent host under the kinds `nemotron` and
/// `systemone`.
pub struct SystemOneProviderAdapter {
    kind: String,
}

impl SystemOneProviderAdapter {
    /// Create an adapter handling the given configuration `kind`.
    pub fn new(kind: impl Into<String>) -> Self {
        Self { kind: kind.into() }
    }

    /// Built-in `nemotron` kind alias.
    pub fn nemotron() -> Self {
        Self::new("nemotron")
    }

    /// Built-in `systemone` kind alias.
    pub fn systemone() -> Self {
        Self::new("systemone")
    }
}

impl DecisionProviderAdapter for SystemOneProviderAdapter {
    fn kind(&self) -> &str {
        &self.kind
    }

    fn description(&self) -> &str {
        "NVIDIA SystemOne / Nemotron noul decision model adapter"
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
                "question_id",
                "instructions",
                "criteria_true",
                "criteria_false",
            ],
            "provider",
        )?;
        let url = required_option_string(&config.options, "url", "provider")?;
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(DecisionConfigError::InvalidField {
                field: "provider.url".into(),
                reason: "must be an http(s) URL".into(),
            });
        }
        required_option_string(&config.options, "model_id", "provider")?;
        resolve_option_api_key(&config.options, "provider")?;
        SystemOneOptions::from_config(config)?;
        Ok(())
    }

    fn create(&self, config: &ProviderConfig) -> Result<Arc<dyn DecisionProvider>, DecisionError> {
        self.validate(config)?;
        let url = required_option_string(&config.options, "url", "provider")?;
        let api_key = resolve_option_api_key(&config.options, "provider")?;
        let model_id = required_option_string(&config.options, "model_id", "provider")?;
        let model_version = optional_option_string(&config.options, "model_version", "provider")?
            .unwrap_or_else(|| "1".into());
        let timeout_ms =
            optional_positive_u64(&config.options, "timeout_ms", "provider")?.unwrap_or(5_000);
        let id = optional_option_string(&config.options, "id", "provider")?
            .unwrap_or_else(|| self.kind.clone());
        let options = SystemOneOptions::from_config(config)?;
        Ok(Arc::new(SystemOneAdapter::http(
            id,
            url,
            api_key,
            model_id,
            model_version,
            timeout_ms,
            options,
        )))
    }
}

/// Per-request question defaults configured on the adapter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemOneOptions {
    /// Question key under `questions`; otherwise derived from the request
    /// input / contract id.
    pub question_id: Option<String>,
    /// Instructions text; otherwise from request input or contract description.
    pub instructions: Option<String>,
    /// `criteria.true` text; otherwise from request input or contract rubric.
    pub criteria_true: Option<String>,
    /// `criteria.false` text; otherwise from request input or contract rubric.
    pub criteria_false: Option<String>,
}

impl SystemOneOptions {
    fn from_config(config: &ProviderConfig) -> Result<Self, DecisionConfigError> {
        let non_empty = |key: &str| -> Result<Option<String>, DecisionConfigError> {
            Ok(optional_option_string(&config.options, key, "provider")?
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()))
        };
        Ok(Self {
            question_id: non_empty("question_id")?,
            instructions: non_empty("instructions")?,
            criteria_true: non_empty("criteria_true")?,
            criteria_false: non_empty("criteria_false")?,
        })
    }
}

/// Decision provider speaking the SystemOne `questions`/`noul` wire shape.
pub struct SystemOneAdapter {
    id: String,
    model_id: String,
    model_version: String,
    transport: Box<dyn JsonHttpTransport>,
    capabilities: ProviderCapabilities,
    options: SystemOneOptions,
}

impl SystemOneAdapter {
    /// Build a reqwest-backed adapter. No network call happens at construction.
    #[allow(clippy::too_many_arguments)]
    pub fn http(
        id: impl Into<String>,
        url: impl Into<String>,
        api_key: Option<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        timeout_ms: u64,
        options: SystemOneOptions,
    ) -> Self {
        let url = url.into();
        let transport = ReqwestJsonTransport::new(url, api_key, timeout_ms).unwrap_or_else(|_| {
            ReqwestJsonTransport::new("http://127.0.0.1:0/decision", None, timeout_ms)
                .expect("fallback client")
        });
        Self::with_transport(
            id,
            model_id,
            model_version,
            Box::new(transport),
            default_capabilities(),
            options,
        )
    }

    /// Build an adapter over an arbitrary transport (fixtures/tests).
    pub fn with_transport(
        id: impl Into<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        transport: Box<dyn JsonHttpTransport>,
        capabilities: ProviderCapabilities,
        options: SystemOneOptions,
    ) -> Self {
        Self {
            id: id.into(),
            model_id: model_id.into(),
            model_version: model_version.into(),
            transport,
            capabilities,
            options,
        }
    }

    /// Build the SystemOne wire request for one domain request, for fixtures
    /// and diagnostics.
    pub fn build_wire_request(
        &self,
        request: &DecisionRequest,
        contract: &DecisionContract,
    ) -> Result<Value, ProviderError> {
        if request.decision_type != DecisionType::Binary {
            return Err(ProviderError::Protocol(format!(
                "SystemOne noul adapter supports binary decisions only, got {:?}",
                request.decision_type
            )));
        }
        let state = state_text(request);
        if state.trim().is_empty() {
            return Err(ProviderError::Protocol(
                "SystemOne request needs a non-empty state".into(),
            ));
        }
        let question_id = self
            .options
            .question_id
            .clone()
            .or_else(|| {
                request
                    .input
                    .get("question_id")
                    .and_then(Value::as_str)
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_else(|| sanitize_id(contract.id.as_str()));
        let instructions = self
            .options
            .instructions
            .clone()
            .or_else(|| non_empty_input_str(request, "instructions"))
            .unwrap_or_else(|| contract.description.clone());
        let (criteria_true, criteria_false) = criteria_text(request, contract, &self.options);
        let mut questions = Map::new();
        questions.insert(
            question_id,
            json!({
                "type": "noul",
                "instructions": instructions,
                "criteria": {
                    "true": criteria_true,
                    "false": criteria_false,
                },
            }),
        );
        Ok(json!({
            "model": self.model_id,
            "state": state,
            "questions": Value::Object(questions),
        }))
    }

    /// Parse a SystemOne response payload into a domain provider result.
    pub fn parse_wire_response(
        &self,
        payload: Value,
        question_id: &str,
    ) -> Result<ProviderResult, ProviderError> {
        parse_response(
            payload,
            question_id,
            &self.id,
            &self.model_id,
            &self.model_version,
        )
    }
}

fn default_capabilities() -> ProviderCapabilities {
    ProviderCapabilities {
        decision_types: vec![DecisionType::Binary],
        max_candidates: 0,
        supports_probabilities: false,
        supports_rank_only: false,
        max_data_classification: DataClassification::Confidential,
        estimated_latency_ms: 1_000,
        estimated_cost_micros: 0,
        extra_capabilities: vec!["nemotron".into(), "systemone".into(), "noul".into()],
    }
}

#[async_trait]
impl DecisionProvider for SystemOneAdapter {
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
        contract: &DecisionContract,
        cancel: &CancelToken,
    ) -> Result<ProviderResult, ProviderError> {
        cancel.check()?;
        let payload = self.build_wire_request(request, contract)?;
        let question_id = payload
            .get("questions")
            .and_then(Value::as_object)
            .and_then(|questions| questions.keys().next())
            .cloned()
            .unwrap_or_default();
        let response = self.transport.post(payload).await?;
        cancel.check()?;
        parse_response(
            response,
            &question_id,
            &self.id,
            &self.model_id,
            &self.model_version,
        )
    }
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn state_text(request: &DecisionRequest) -> String {
    if let Some(state) = request.input.get("state").and_then(Value::as_str) {
        return state.to_string();
    }
    let mut lines = Vec::new();
    match &request.input {
        Value::Object(map) => {
            for (key, value) in map {
                lines.push(format!("{key}: {}", value_text(value)));
            }
        }
        Value::Null => {}
        other => lines.push(value_text(other)),
    }
    for item in &request.context.items {
        lines.push(format!("{}: {}", item.key, value_text(&item.value)));
    }
    lines.join("\n")
}

fn non_empty_input_str(request: &DecisionRequest, key: &str) -> Option<String> {
    request
        .input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn input_criteria(request: &DecisionRequest) -> (Option<String>, Option<String>) {
    let true_text = request
        .input
        .get("criteria")
        .and_then(|criteria| criteria.get("true"))
        .and_then(Value::as_str)
        .or_else(|| request.input.get("criteria_true").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let false_text = request
        .input
        .get("criteria")
        .and_then(|criteria| criteria.get("false"))
        .and_then(Value::as_str)
        .or_else(|| request.input.get("criteria_false").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    (true_text, false_text)
}

fn rubric_criteria(contract: &DecisionContract) -> (Option<String>, Option<String>) {
    let find = |names: &[&str]| -> Option<String> {
        contract
            .rubric
            .iter()
            .find(|item| {
                names
                    .iter()
                    .any(|name| item.criterion.eq_ignore_ascii_case(name))
            })
            .map(|item| item.description.clone())
    };
    (find(&["true", "positive"]), find(&["false", "negative"]))
}

fn criteria_text(
    request: &DecisionRequest,
    contract: &DecisionContract,
    options: &SystemOneOptions,
) -> (String, String) {
    let (input_true, input_false) = input_criteria(request);
    let (rubric_true, rubric_false) = rubric_criteria(contract);
    let fallback_from_string = request
        .input
        .get("criteria")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|criteria| {
            (
                format!("The result satisfies the criteria: {criteria}"),
                format!("The result does not satisfy the criteria: {criteria}"),
            )
        });
    let default_true =
        rubric_true.or_else(|| fallback_from_string.as_ref().map(|pair| pair.0.clone()));
    let default_false =
        rubric_false.or_else(|| fallback_from_string.as_ref().map(|pair| pair.1.clone()));
    (
        input_true
            .or_else(|| options.criteria_true.clone())
            .or(default_true)
            .unwrap_or_else(|| "The answer is true.".into()),
        input_false
            .or_else(|| options.criteria_false.clone())
            .or(default_false)
            .unwrap_or_else(|| "The answer is false.".into()),
    )
}

fn is_abstain_text(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "abstain" | "abstained" | "unknown" | "uncertain" | "insufficient_evidence" | "null"
    )
}

fn bool_from_value(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "positive" => Some(true),
            "false" | "no" | "0" | "negative" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

struct ParsedAnswer {
    label: Option<bool>,
    abstained: bool,
    reason: Option<String>,
    score: Option<f64>,
}

fn parse_answer(value: &Value) -> Option<ParsedAnswer> {
    if let Some(label) = bool_from_value(value) {
        return Some(ParsedAnswer {
            label: Some(label),
            abstained: false,
            reason: None,
            score: None,
        });
    }
    if let Value::String(text) = value
        && is_abstain_text(text)
    {
        return Some(ParsedAnswer {
            label: None,
            abstained: true,
            reason: Some(text.clone()),
            score: None,
        });
    }
    let Value::Object(map) = value else {
        return None;
    };
    let str_field = |keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|key| {
            map.get(*key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|text| !text.trim().is_empty())
        })
    };
    let score = [
        "score",
        "confidence",
        "probability",
        "calibrated_confidence",
    ]
    .iter()
    .find_map(|key| map.get(*key).and_then(Value::as_f64))
    .filter(|value| value.is_finite());
    let explicit_abstain = map
        .get("abstained")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || str_field(&["answer", "label", "value", "result"])
            .is_some_and(|text| is_abstain_text(&text));
    let reason = str_field(&["abstain_reason", "reason", "explanation", "rationale"]);
    let mut label = [
        "label", "answer", "value", "result", "positive", "noul", "decision",
    ]
    .iter()
    .find_map(|key| map.get(*key).and_then(bool_from_value));
    if label.is_none() {
        for key in ["answer", "value", "result"] {
            if let Some(inner) = map.get(key).and_then(Value::as_object) {
                label = ["label", "value", "answer", "positive"]
                    .iter()
                    .find_map(|key| inner.get(*key).and_then(bool_from_value));
                if label.is_some() {
                    break;
                }
            }
        }
    }
    // SystemOne noul answers carry `noul` as the probability of the positive
    // (true/yes) label and `probabilities` as {yes, no}; pick the argmax label.
    if label.is_none()
        && let Some(probabilities) = map.get("probabilities").and_then(Value::as_object)
    {
        let yes = probabilities
            .get("yes")
            .or_else(|| probabilities.get("true"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite());
        let no = probabilities
            .get("no")
            .or_else(|| probabilities.get("false"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite());
        if let (Some(yes), Some(no)) = (yes, no) {
            label = Some(yes >= no);
        }
    }
    if label.is_none()
        && let Some(noul) = map
            .get("noul")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
    {
        label = Some(noul >= 0.5);
    }
    if !explicit_abstain && label.is_none() {
        return None;
    }
    Some(ParsedAnswer {
        label,
        abstained: explicit_abstain,
        reason,
        score,
    })
}

fn question_answer<'a>(payload: &'a Value, question_id: &str) -> Option<&'a Value> {
    for key in ["answers", "results", "questions", "outputs", "decisions"] {
        let Some(section) = payload.get(key) else {
            continue;
        };
        if let Some(value) = section.get(question_id) {
            return Some(value);
        }
        if let Some(array) = section.as_array() {
            for entry in array {
                let id = entry
                    .get("id")
                    .or_else(|| entry.get("question_id"))
                    .or_else(|| entry.get("question"))
                    .and_then(Value::as_str);
                if id == Some(question_id) {
                    return Some(entry);
                }
            }
        }
    }
    payload.get(question_id).filter(|value| !value.is_array())
}

fn choice_content(payload: &Value) -> Option<Value> {
    let content = payload
        .get("choices")?
        .as_array()?
        .first()?
        .get("message")?
        .get("content")?;
    if let Some(text) = content.as_str() {
        serde_json::from_str::<Value>(text).ok()
    } else {
        Some(content.clone())
    }
}

fn usage_from(payload: &Value) -> ProviderUsage {
    let Some(usage) = payload.get("usage") else {
        return ProviderUsage::default();
    };
    let tokens = |keys: &[&str]| -> u32 {
        keys.iter()
            .find_map(|key| usage.get(*key).and_then(Value::as_u64))
            .unwrap_or(0) as u32
    };
    ProviderUsage {
        input_tokens: tokens(&["input_tokens", "prompt_tokens"]),
        output_tokens: tokens(&["output_tokens", "completion_tokens"]),
        cost_micros: usage
            .get("cost_micros")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        latency_ms: usage.get("latency_ms").and_then(Value::as_u64).unwrap_or(0),
    }
}

fn parse_response(
    payload: Value,
    question_id: &str,
    provider_id: &str,
    model_id: &str,
    model_version: &str,
) -> Result<ProviderResult, ProviderError> {
    if payload.get("output").is_some() || payload.get("protocol_version").is_some() {
        return HttpJsonAdapter::parse_wire_response(payload, provider_id, model_id, model_version);
    }
    let source = choice_content(&payload).unwrap_or_else(|| payload.clone());
    let model = source
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| payload.get("model").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(model_id)
        .to_string();
    let usage = usage_from(&source);
    let top_abstained = source
        .get("abstained")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let top_reason = source
        .get("abstain_reason")
        .or_else(|| source.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let top_score = source
        .get("confidence")
        .or_else(|| source.get("score"))
        .and_then(Value::as_f64);
    let answer = question_answer(&source, question_id);
    let parsed = answer.and_then(parse_answer);
    if answer.is_none() && !top_abstained {
        return Err(ProviderError::Malformed(format!(
            "SystemOne response has no answer for question `{question_id}`"
        )));
    }
    let abstained = top_abstained || parsed.as_ref().is_some_and(|parsed| parsed.abstained);
    let label = parsed.as_ref().and_then(|parsed| parsed.label);
    if !abstained && label.is_none() {
        return Err(ProviderError::Malformed(format!(
            "SystemOne answer for `{question_id}` has no boolean label"
        )));
    }
    let score = parsed
        .as_ref()
        .and_then(|parsed| parsed.score)
        .or(top_score);
    let mut result = ProviderResult {
        protocol_version: CURRENT_PROTOCOL_VERSION,
        provider_id: provider_id.to_string(),
        model_id: model,
        model_version: model_version.to_string(),
        output: ProviderOutput::Binary(BinaryOutput { label, score }),
        claimed_confidence: score,
        usage,
        abstained,
        abstain_reason: if abstained {
            parsed.and_then(|parsed| parsed.reason).or(top_reason)
        } else {
            None
        },
    };
    if let Some(model) = source.get("model").and_then(Value::as_str) {
        result.model_id = model.to_string();
    }
    Ok(result)
}
