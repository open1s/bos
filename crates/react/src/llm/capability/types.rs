//! Provider-independent model capability facts, provenance and budgets.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A provider family a discovery adapter understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderType {
    /// OpenAI's own API.
    OpenAi,
    /// Any OpenAI-compatible `/models` endpoint.
    OpenAiCompatible,
    /// OpenRouter, which advertises context per model in `/models`.
    OpenRouter,
    /// NVIDIA NIM and its deployment metadata.
    NvidiaNim,
    /// Anthropic Messages API.
    Anthropic,
    /// Ollama local server.
    Ollama,
    /// oMLX local server.
    OmLx,
    /// vLLM server.
    Vllm,
    /// SGLang server.
    Sglang,
    /// Hugging Face model repository metadata.
    HuggingFace,
    /// A local GGUF model file.
    Gguf,
}

impl ProviderType {
    /// The stable name used in source ids and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiCompatible => "openai_compatible",
            Self::OpenRouter => "openrouter",
            Self::NvidiaNim => "nvidia_nim",
            Self::Anthropic => "anthropic",
            Self::Ollama => "ollama",
            Self::OmLx => "omlx",
            Self::Vllm => "vllm",
            Self::Sglang => "sglang",
            Self::HuggingFace => "huggingface",
            Self::Gguf => "gguf",
        }
    }

    /// Infer the adapter family from a provider id, base URL and protocol.
    ///
    /// This only selects which discovery endpoint to ask; it never supplies a
    /// context limit of its own.
    pub fn infer(provider_id: &str, base_url: &str, api_mode: Option<&str>) -> Self {
        let id = provider_id.to_ascii_lowercase();
        let url = base_url.to_ascii_lowercase();
        if id.contains("nvidia") || url.contains("nvidia.com") {
            return Self::NvidiaNim;
        }
        if id.contains("openrouter") || url.contains("openrouter.ai") {
            return Self::OpenRouter;
        }
        if id.contains("anthropic") || url.contains("anthropic.com") {
            return Self::Anthropic;
        }
        if id == "ollama" || url.contains(":11434") {
            return Self::Ollama;
        }
        if id.contains("vllm") {
            return Self::Vllm;
        }
        if id.contains("sglang") {
            return Self::Sglang;
        }
        if id.contains("omlx") {
            return Self::OmLx;
        }
        if id.contains("huggingface") || url.contains("huggingface.co") {
            return Self::HuggingFace;
        }
        if id.contains("gguf") {
            return Self::Gguf;
        }
        if id == "openai" || url.contains("api.openai.com") {
            return Self::OpenAi;
        }
        if api_mode.is_some_and(|mode| mode.eq_ignore_ascii_case("anthropic")) {
            return Self::Anthropic;
        }
        Self::OpenAiCompatible
    }
}

/// How much discovery effort to spend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryLevel {
    /// List models only.
    Basic,
    /// Also query optional per-model metadata endpoints when supported.
    #[default]
    Standard,
    /// Include deeper provider-specific probes.
    Comprehensive,
}

/// Where a fact was observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CapabilitySource {
    /// Stable source identifier, for example `nvidia_nim.models`.
    pub id: String,
    /// A human-readable endpoint or file label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The exact endpoint or path queried, when one was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

impl CapabilitySource {
    /// Build a source with a stable id and label.
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: Some(label.into()),
            endpoint: None,
        }
    }

    /// Attach the queried endpoint to this source.
    pub fn at(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }
}

/// The scope a fact applies to. Only model-scoped facts are architecture
/// declarations; deployment and runtime facts can change without the model
/// changing.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityScope {
    /// Declared by the model architecture itself.
    #[default]
    Model,
    /// Advertised or enforced by the provider API.
    Provider,
    /// Configured by the provider or deployment.
    Deployment,
    /// Reported by the concrete runtime instance.
    RuntimeInstance,
    /// Applied to one request.
    Request,
}

/// How strongly the evidence is trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceConfidence {
    /// Confirmed by the running deployment.
    Verified,
    /// Explicitly advertised by a provider or model source.
    Advertised,
    /// An explicit user assumption or derived value; never called verified.
    Inferred,
    /// Present but unusable (malformed or semantically unknown).
    #[default]
    Unknown,
}

/// One observed capability fact with provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CapabilityEvidence {
    /// Normalized capability name, for example `context.total_max`.
    pub capability: String,
    /// Normalized value, for example a token count.
    pub value: Value,
    /// The raw provider value before normalization, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_value: Option<Value>,
    /// Where the fact came from.
    pub source: CapabilitySource,
    /// What the fact is scoped to.
    pub scope: CapabilityScope,
    /// How strongly the fact is trusted.
    pub confidence: EvidenceConfidence,
    /// When it was observed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    /// Whether the cache considers this observation expired. Stale evidence is
    /// retained for provenance but excluded from resolution.
    #[serde(default)]
    pub stale: bool,
}

impl Default for CapabilityEvidence {
    fn default() -> Self {
        Self {
            capability: String::new(),
            value: Value::Null,
            raw_value: None,
            source: CapabilitySource::default(),
            scope: CapabilityScope::Model,
            confidence: EvidenceConfidence::Unknown,
            observed_at: None,
            stale: false,
        }
    }
}

impl CapabilityEvidence {
    /// A positive token count carried by this evidence, whether written as a
    /// bare number or as `{"tokens": n}`.
    pub fn tokens(&self) -> Option<u64> {
        self.value
            .as_u64()
            .or_else(|| self.value.get("tokens").and_then(Value::as_u64))
            .filter(|value| *value > 0)
    }
}

/// Resolved total-context limits, kept separate by their source scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ContextCapabilities {
    /// Model-declared architecture maximum.
    pub architecture_max: Option<u64>,
    /// Deployment/runtime configured maximum.
    pub runtime_max: Option<u64>,
    /// Provider-enforced maximum.
    pub provider_max: Option<u64>,
    /// Request-scoped maximum, when one was supplied.
    pub request_max: Option<u64>,
    /// Minimum applicable upper bound, or `None` when unknown.
    pub effective_total_max: Option<u64>,
    /// A prompt/input-only bound, kept separate from total sequence length.
    pub input_max: Option<u64>,
    /// Confidence of the resolved total. `None` when unknown.
    pub effective_confidence: Option<EvidenceConfidence>,
    /// Whether the total came only from an explicit user assumption.
    #[serde(default)]
    pub assumed: bool,
}

/// Generation-related limits reported by discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GenerationCapabilities {
    /// Maximum output/completion tokens.
    pub max_output_tokens: Option<u64>,
}

/// Input/output modalities a model advertises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ModelModalities {
    /// Input modalities such as `text` and `image`.
    pub input: Vec<String>,
    /// Output modalities such as `text`.
    pub output: Vec<String>,
}

/// Boolean model features advertised by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ModelFeatures {
    /// Tool / function calling support.
    pub tools: Option<bool>,
    /// Reasoning or thinking controls.
    pub reasoning: Option<bool>,
    /// Streaming support.
    pub streaming: Option<bool>,
    /// Structured output support.
    pub structured_output: Option<bool>,
}

/// One resolution note: ignored evidence, stale data, or a conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDiagnostic {
    /// Stable diagnostic code.
    pub code: String,
    /// Human-readable explanation.
    pub message: String,
    /// The capability the diagnostic is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
}

impl CapabilityDiagnostic {
    /// Build a diagnostic.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            capability: None,
        }
    }

    /// Attach the affected capability.
    pub fn for_capability(mut self, capability: impl Into<String>) -> Self {
        self.capability = Some(capability.into());
        self
    }
}

/// Resolved capabilities for one model, with all evidence preserved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ModelCapabilities {
    /// Model identifier the facts describe.
    pub model_id: String,
    /// Provider identifier the facts were observed through.
    pub provider_id: String,
    /// Resolved context limits.
    pub context: ContextCapabilities,
    /// Resolved generation limits.
    pub generation: GenerationCapabilities,
    /// Advertised modalities.
    pub modalities: ModelModalities,
    /// Advertised features.
    pub features: ModelFeatures,
    /// Every fact collected, including ignored, stale and conflicting quotes.
    pub evidence: Vec<CapabilityEvidence>,
    /// Resolution diagnostics.
    pub diagnostics: Vec<CapabilityDiagnostic>,
    /// Non-fatal discovery warnings.
    pub warnings: Vec<String>,
}

impl ModelCapabilities {
    /// An identity-only model with no facts yet. Its limits remain unknown.
    pub fn unknown(model_id: impl Into<String>, provider_id: impl Into<String>) -> Self {
        Self {
            model_id: model_id.into(),
            provider_id: provider_id.into(),
            ..Self::default()
        }
    }

    /// The effective context window as the runtime's 32-bit budget.
    pub fn context_window_u32(&self) -> Option<u32> {
        self.context
            .effective_total_max
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
    }
}

/// Explicit, typed user override for context resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ContextOverride {
    /// Impose a stricter upper bound. When no fact exists this is still an
    /// explicit cap, marked as inferred rather than verified.
    Cap {
        /// Maximum total context in tokens.
        max_tokens: u64,
    },
    /// Supply a fallback only when discovery found no total limit.
    Assume {
        /// Assumed total context in tokens.
        tokens: u64,
    },
    /// Exclude evidence from one source id.
    Ignore {
        /// Source id to ignore, for example `nvidia_nim.models`.
        source: String,
    },
}

/// Typed overrides applied during resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CapabilityOverrides {
    /// Overrides in the order they were declared.
    pub context: Vec<ContextOverride>,
}

impl CapabilityOverrides {
    /// An empty override set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a cap.
    pub fn cap(mut self, max_tokens: u64) -> Self {
        self.context.push(ContextOverride::Cap { max_tokens });
        self
    }

    /// Add an assumption fallback.
    pub fn assume(mut self, tokens: u64) -> Self {
        self.context.push(ContextOverride::Assume { tokens });
        self
    }

    /// Ignore one source id.
    pub fn ignore(mut self, source: impl Into<String>) -> Self {
        self.context.push(ContextOverride::Ignore {
            source: source.into(),
        });
        self
    }

    /// The strictest positive cap declared, if any.
    pub fn cap_max(&self) -> Option<u64> {
        self.context
            .iter()
            .filter_map(|entry| match entry {
                ContextOverride::Cap { max_tokens } if *max_tokens > 0 => Some(*max_tokens),
                _ => None,
            })
            .min()
    }

    /// The strictest positive assumption declared, if any.
    pub fn assumed_max(&self) -> Option<u64> {
        self.context
            .iter()
            .filter_map(|entry| match entry {
                ContextOverride::Assume { tokens } if *tokens > 0 => Some(*tokens),
                _ => None,
            })
            .min()
    }

    /// Ignored source ids.
    pub fn ignored_sources(&self) -> Vec<&str> {
        self.context
            .iter()
            .filter_map(|entry| match entry {
                ContextOverride::Ignore { source } if !source.trim().is_empty() => {
                    Some(source.trim())
                }
                _ => None,
            })
            .collect()
    }

    /// Whether there is nothing to apply.
    pub fn is_empty(&self) -> bool {
        self.context.is_empty()
    }
}

/// Request-specific reservations for the context budget calculator.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContextBudgetRequest {
    /// Tokens reserved for system instructions.
    pub system_tokens: u64,
    /// Tokens contributed by the conversation so far.
    pub conversation_tokens: u64,
    /// Tokens contributed by tool definitions and payloads.
    pub tool_payload_tokens: u64,
    /// Any other prompt reservation.
    pub other_reserved_tokens: u64,
    /// Output tokens reserved for the completion.
    pub requested_output_tokens: Option<u64>,
    /// A request-scoped total limit, when the caller has one.
    pub request_max_tokens: Option<u64>,
    /// Whether the token counts are estimates rather than tokenizer counts.
    pub estimates: bool,
}

/// Outcome of context budget arithmetic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextBudgetOutcome {
    /// The request fits and leaves this many input tokens unused.
    Fits {
        /// Remaining input capacity in tokens.
        available_input_tokens: u64,
    },
    /// The prompt reservations exceed the input capacity.
    Exceeds {
        /// Tokens by which the request exceeds the input capacity.
        shortfall_tokens: u64,
    },
    /// The total limit is unknown, so admission cannot be decided.
    UnknownLimit,
    /// The reserved output leaves no input capacity.
    NoCapacityForOutput,
}

/// Calculated per-request context budget. Never underflows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextBudget {
    /// Effective total context used, after request-scoped limits.
    pub total_limit: Option<u64>,
    /// Input capacity after reserving output.
    pub max_input_tokens: Option<u64>,
    /// Sum of prompt reservations, saturating on overflow.
    pub reserved_prompt_tokens: u64,
    /// Remaining input capacity, when the request fits.
    pub available_input_tokens: Option<u64>,
    /// Calculation outcome.
    pub outcome: ContextBudgetOutcome,
    /// Whether the token counts were estimates.
    pub estimates: bool,
}

/// Calculate the request input budget from a resolved total context.
pub fn calculate_context_budget(
    capabilities: &ModelCapabilities,
    request: &ContextBudgetRequest,
) -> ContextBudget {
    let mut total = capabilities.context.effective_total_max;
    if let Some(request_max) = request.request_max_tokens.filter(|value| *value > 0) {
        total = Some(total.map_or(request_max, |value| value.min(request_max)));
    }
    let Some(total) = total.filter(|value| *value > 0) else {
        return ContextBudget {
            total_limit: None,
            max_input_tokens: None,
            reserved_prompt_tokens: prompt_reservations(request),
            available_input_tokens: None,
            outcome: ContextBudgetOutcome::UnknownLimit,
            estimates: request.estimates,
        };
    };
    let output = request.requested_output_tokens.unwrap_or(0);
    let Some(mut max_input) = total.checked_sub(output).filter(|value| *value > 0) else {
        return ContextBudget {
            total_limit: Some(total),
            max_input_tokens: None,
            reserved_prompt_tokens: prompt_reservations(request),
            available_input_tokens: None,
            outcome: ContextBudgetOutcome::NoCapacityForOutput,
            estimates: request.estimates,
        };
    };
    if let Some(input_max) = capabilities.context.input_max.filter(|value| *value > 0) {
        max_input = max_input.min(input_max);
    }
    let prompt = prompt_reservations(request);
    let (outcome, available) = if prompt <= max_input {
        (
            ContextBudgetOutcome::Fits {
                available_input_tokens: max_input - prompt,
            },
            Some(max_input - prompt),
        )
    } else {
        (
            ContextBudgetOutcome::Exceeds {
                shortfall_tokens: prompt - max_input,
            },
            None,
        )
    };
    ContextBudget {
        total_limit: Some(total),
        max_input_tokens: Some(max_input),
        reserved_prompt_tokens: prompt,
        available_input_tokens: available,
        outcome,
        estimates: request.estimates,
    }
}

fn prompt_reservations(request: &ContextBudgetRequest) -> u64 {
    request
        .system_tokens
        .saturating_add(request.conversation_tokens)
        .saturating_add(request.tool_payload_tokens)
        .saturating_add(request.other_reserved_tokens)
}
