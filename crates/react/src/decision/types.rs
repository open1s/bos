//! Provider-neutral decision domain types.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::context::DecisionContext;

/// Wire protocol version shared by providers and the evaluator.
pub const CURRENT_PROTOCOL_VERSION: u16 = 1;

/// Stable identifier for one decision invocation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DecisionId(String);

impl DecisionId {
    /// Mint a fresh identifier.
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    /// View the identifier as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for DecisionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for DecisionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Stable identifier for one decision request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DecisionRequestId(String);

impl DecisionRequestId {
    /// Mint a fresh identifier.
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    /// Build an identifier from a known string, e.g. a recorded fixture id.
    pub fn from_id(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// View the identifier as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for DecisionRequestId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for DecisionRequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Contract identifier, e.g. `tool.ranking`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DecisionContractId(String);

impl DecisionContractId {
    /// Build an identifier, rejecting an empty name.
    pub fn new(id: impl Into<String>) -> Result<Self, DecisionError> {
        let id = id.into();
        if id.trim().is_empty() {
            return Err(DecisionError::Contract(
                "contract id must not be empty".into(),
            ));
        }
        Ok(Self(id))
    }

    /// View the identifier as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DecisionContractId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Semantic version of a decision contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DecisionContractVersion {
    /// Major version; incompatible semantics bump it.
    pub major: u32,
    /// Minor version; additive changes bump it.
    pub minor: u32,
    /// Patch version.
    pub patch: u32,
}

impl DecisionContractVersion {
    /// Create a version triple.
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl fmt::Display for DecisionContractVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl Serialize for DecisionContractVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for DecisionContractVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl FromStr for DecisionContractVersion {
    type Err = DecisionError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts = text.split('.');
        let parse = |part: Option<&str>| -> Result<u32, DecisionError> {
            part.ok_or_else(|| DecisionError::Contract(format!("invalid version `{text}`")))?
                .parse::<u32>()
                .map_err(|_| DecisionError::Contract(format!("invalid version `{text}`")))
        };
        let version = Self::new(
            parse(parts.next())?,
            parse(parts.next())?,
            parse(parts.next())?,
        );
        if parts.next().is_some() {
            return Err(DecisionError::Contract(format!("invalid version `{text}`")));
        }
        Ok(version)
    }
}

/// Reference to one exact contract version.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractRef {
    /// Contract identifier.
    pub id: DecisionContractId,
    /// Exact semantic version; expired or retired versions are rejected.
    pub version: DecisionContractVersion,
}

/// The finite decision capability a contract asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionType {
    /// Pick one member of an explicit candidate set.
    Choice,
    /// Score explicit candidates; scores are not probabilities unless declared.
    Score,
    /// Yes/no decision. Maps 1:1 to Jev's Noul semantics: `true` is positive.
    Binary,
}

/// Data sensitivity; context above a provider's ceiling is never sent.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DataClassification {
    /// Safe to disclose.
    Public,
    /// Workspace-internal data.
    #[default]
    Internal,
    /// Confidential data; requires explicit opt-in.
    Confidential,
    /// Secret data; never leaves the process.
    Secret,
}

/// Risk carried by a candidate; advisory metadata only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionRisk {
    /// Read-only or reversible.
    Low,
    /// Reversible with some side effects.
    Medium,
    /// Hard to reverse or affects shared state.
    High,
    /// Irreversible or security-sensitive.
    Critical,
}

/// One candidate the runtime offers for the decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionCandidate {
    /// Stable candidate id; the model may only reference this id.
    pub id: String,
    /// Human-readable description.
    pub description: String,
    /// Typed attributes derived from trusted runtime state.
    #[serde(default)]
    pub attributes: BTreeMap<String, serde_json::Value>,
    /// Optional risk metadata.
    #[serde(default)]
    pub risk: Option<DecisionRisk>,
}

impl DecisionCandidate {
    /// Create a candidate with no attributes or risk.
    pub fn new(id: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
            attributes: BTreeMap::new(),
            risk: None,
        }
    }

    /// Attach a typed attribute.
    pub fn with_attribute(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.attributes.insert(key.into(), value);
        self
    }

    /// Attach risk metadata.
    pub fn with_risk(mut self, risk: DecisionRisk) -> Self {
        self.risk = Some(risk);
        self
    }
}

/// Token, cost and latency ceiling for one decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DecisionBudget {
    /// Maximum total tokens.
    pub max_tokens: Option<u32>,
    /// Maximum cost in micro-currency units.
    pub max_cost_micros: Option<u64>,
    /// Maximum wall latency in milliseconds.
    pub max_latency_ms: Option<u64>,
}

/// Trace/task/turn correlation carried through the decision lifecycle.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Correlation {
    /// Trace identifier.
    pub trace_id: Option<String>,
    /// Task identifier.
    pub task_id: Option<String>,
    /// Turn identifier.
    pub turn_id: Option<String>,
    /// Session identifier.
    pub session_id: Option<String>,
    /// Invocation identifier.
    pub invocation_id: Option<String>,
}

/// A finite decision request; all candidates are supplied by the runtime.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRequest {
    /// Unique id of this request.
    pub request_id: DecisionRequestId,
    /// Exact contract version to evaluate against.
    pub contract: ContractRef,
    /// Decision type; must match the contract.
    pub decision_type: DecisionType,
    /// Validated typed input.
    pub input: serde_json::Value,
    /// Non-empty, uniquely identified candidate set.
    pub candidates: Vec<DecisionCandidate>,
    /// Minimal context built from trusted runtime state.
    #[serde(default)]
    pub context: DecisionContext,
    /// Correlation ids.
    #[serde(default)]
    pub correlation: Correlation,
    /// Deadline in milliseconds from dispatch.
    #[serde(default)]
    pub deadline_ms: Option<u64>,
    /// Budget ceiling.
    #[serde(default)]
    pub budget: DecisionBudget,
    /// Highest sensitivity present in this request.
    #[serde(default)]
    pub data_classification: DataClassification,
    /// Principal on whose behalf the decision is made.
    #[serde(default)]
    pub principal: Option<String>,
    /// Workspace boundary the decision belongs to.
    #[serde(default)]
    pub workspace: Option<String>,
}

impl DecisionRequest {
    /// Build a choice request bound to one contract.
    pub fn choice(
        contract: ContractRef,
        decision_type: DecisionType,
        input: serde_json::Value,
        candidates: Vec<DecisionCandidate>,
    ) -> Self {
        Self {
            request_id: DecisionRequestId::new(),
            contract,
            decision_type,
            input,
            candidates,
            context: DecisionContext::default(),
            correlation: Correlation::default(),
            deadline_ms: None,
            budget: DecisionBudget::default(),
            data_classification: DataClassification::default(),
            principal: None,
            workspace: None,
        }
    }

    /// Attach context.
    pub fn with_context(mut self, context: DecisionContext) -> Self {
        self.context = context;
        self
    }

    /// Attach correlation ids.
    pub fn with_correlation(mut self, correlation: Correlation) -> Self {
        self.correlation = correlation;
        self
    }

    /// Set the deadline in milliseconds.
    pub fn with_deadline_ms(mut self, deadline_ms: u64) -> Self {
        self.deadline_ms = Some(deadline_ms);
        self
    }

    /// Set the budget.
    pub fn with_budget(mut self, budget: DecisionBudget) -> Self {
        self.budget = budget;
        self
    }

    /// Set the data classification.
    pub fn with_data_classification(mut self, data_classification: DataClassification) -> Self {
        self.data_classification = data_classification;
        self
    }
}

/// One scored candidate in a provider result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateScore {
    /// Candidate id from the request.
    pub candidate_id: String,
    /// Ordinal score; absent for rank-only providers.
    #[serde(default)]
    pub score: Option<f64>,
    /// 1-based rank; absent when the provider only supplies scores.
    #[serde(default)]
    pub rank: Option<u32>,
    /// Explanatory metadata; never treated as evidence.
    #[serde(default)]
    pub explanation: Option<String>,
}

impl CandidateScore {
    /// A candidate with an ordinal score.
    pub fn scored(candidate_id: impl Into<String>, score: f64) -> Self {
        Self {
            candidate_id: candidate_id.into(),
            score: Some(score),
            rank: None,
            explanation: None,
        }
    }
}

/// One probability mass in an explicit distribution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbabilityEntry {
    /// Candidate id.
    pub candidate_id: String,
    /// Probability in `[0, 1]`.
    pub probability: f64,
}

/// Choice output: a ranking, optionally with an explicit probability distribution.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ChoiceOutput {
    /// Ordered candidate ranking.
    pub ranked: Vec<CandidateScore>,
    /// Explicit probability distribution, when the provider claims one.
    pub probabilities: Option<Vec<ProbabilityEntry>>,
}

/// Score output: per-candidate ordinal scores.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ScoreOutput {
    /// Scored candidates.
    pub scored: Vec<CandidateScore>,
}

/// Binary output; `label` is required unless the provider abstained.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BinaryOutput {
    /// `true` is the positive class (Jev Noul `true`).
    pub label: Option<bool>,
    /// Optional score in `[0, 1]` toward the positive class.
    pub score: Option<f64>,
}

/// Typed provider output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderOutput {
    /// Choice over an explicit candidate set.
    Choice(ChoiceOutput),
    /// Ordinal candidate scores.
    Score(ScoreOutput),
    /// Binary judgement.
    Binary(BinaryOutput),
}

/// Provider usage and latency.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ProviderUsage {
    /// Input tokens billed.
    pub input_tokens: u32,
    /// Output tokens billed.
    pub output_tokens: u32,
    /// Cost in micro-currency units.
    pub cost_micros: u64,
    /// Provider-reported latency.
    pub latency_ms: u64,
}

/// Provider-neutral result. Unknown wire fields are tolerated for forward
/// compatibility; protocol version mismatches are rejected by the evaluator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderResult {
    /// Protocol version the provider spoke.
    pub protocol_version: u16,
    /// Provider identifier.
    pub provider_id: String,
    /// Model identifier.
    pub model_id: String,
    /// Model version.
    pub model_version: String,
    /// Typed output.
    pub output: ProviderOutput,
    /// Provider raw confidence; never treated as calibrated truth.
    #[serde(default)]
    pub claimed_confidence: Option<f64>,
    /// Resource usage.
    #[serde(default)]
    pub usage: ProviderUsage,
    /// True when the provider declined to decide.
    #[serde(default)]
    pub abstained: bool,
    /// Provider-supplied abstention reason.
    #[serde(default)]
    pub abstain_reason: Option<String>,
}

impl ProviderResult {
    /// Create a result for a choice output.
    pub fn choice(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        output: ChoiceOutput,
    ) -> Self {
        Self {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            model_version: model_version.into(),
            output: ProviderOutput::Choice(output),
            claimed_confidence: None,
            usage: ProviderUsage::default(),
            abstained: false,
            abstain_reason: None,
        }
    }

    /// Create a result for a score output.
    pub fn score(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        output: ScoreOutput,
    ) -> Self {
        Self {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            model_version: model_version.into(),
            output: ProviderOutput::Score(output),
            claimed_confidence: None,
            usage: ProviderUsage::default(),
            abstained: false,
            abstain_reason: None,
        }
    }

    /// Create a result for a binary output.
    pub fn binary(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        output: BinaryOutput,
    ) -> Self {
        Self {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            model_version: model_version.into(),
            output: ProviderOutput::Binary(output),
            claimed_confidence: None,
            usage: ProviderUsage::default(),
            abstained: false,
            abstain_reason: None,
        }
    }

    /// Create a provider abstention.
    pub fn abstain(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        output: ProviderOutput,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            model_version: model_version.into(),
            output,
            claimed_confidence: None,
            usage: ProviderUsage::default(),
            abstained: true,
            abstain_reason: Some(reason.into()),
        }
    }
}

/// Final decision outcome; distinct from the model's raw result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionOutcome {
    /// A validated recommendation passed evaluation.
    Recommended,
    /// Abstention: no recommendation; caller uses its fallback.
    Abstained,
    /// Escalated to a stronger path (e.g. human or full LLM reasoning).
    Escalated,
    /// No provider could answer.
    Unavailable,
    /// Provider answered but the output was invalid.
    InvalidResult,
}

/// Newtype around [`DecisionOutcome`] carrying no extra state; the reason codes
/// live in [`DecisionEvaluation`].
impl fmt::Display for DecisionOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Recommended => "recommended",
            Self::Abstained => "abstained",
            Self::Escalated => "escalated",
            Self::Unavailable => "unavailable",
            Self::InvalidResult => "invalid_result",
        };
        f.write_str(text)
    }
}

/// A validated recommendation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Recommendation {
    /// Chosen candidate plus full ranking.
    Choice {
        /// Selected candidate id.
        candidate_id: String,
        /// Ordered candidate ids.
        ranked: Vec<String>,
        /// Calibrated confidence when available.
        confidence: Option<f64>,
    },
    /// Ordered candidate scores.
    Score {
        /// Candidate id and score pairs, best first.
        scores: Vec<(String, f64)>,
    },
    /// Binary recommendation.
    Binary {
        /// True is the positive class.
        positive: bool,
        /// Calibrated confidence when available.
        confidence: Option<f64>,
    },
}

impl Recommendation {
    /// The chosen candidate id for a choice recommendation.
    pub fn chosen(&self) -> Option<&str> {
        match self {
            Self::Choice { candidate_id, .. } => Some(candidate_id),
            _ => None,
        }
    }
}

/// Why the evaluator reached its outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    /// Provider declined to decide.
    AbstainedByProvider,
    /// Confidence below the active threshold.
    LowConfidence,
    /// No calibration profile applies.
    Uncalibrated,
    /// Not enough labelled samples to calibrate.
    InsufficientCalibrationData,
    /// Calibration profile expired or drifted.
    DistributionShift,
    /// Input is out of the calibrated distribution.
    OutOfDistribution,
    /// No provider supports the request.
    ProviderUnavailable,
    /// Provider exceeded the deadline.
    ProviderTimeout,
    /// Request was cancelled.
    ProviderCancelled,
    /// Provider returned an error.
    ProviderError,
    /// Budget ceiling would be exceeded.
    BudgetExceeded,
    /// Output failed schema/type validation.
    InvalidOutput,
    /// Output referenced a candidate not in the request.
    UnknownCandidate,
    /// Output repeated a candidate id.
    DuplicateCandidate,
    /// Output omitted a candidate required by the contract.
    MissingCandidate,
    /// Output contained NaN or Infinity.
    NonFiniteValue,
    /// Output number fell outside the allowed range.
    OutOfRange,
    /// Probability masses do not sum to one.
    InvalidDistribution,
    /// Output kind does not match the contract's decision type.
    TypeMismatch,
    /// Provider spoke another protocol version.
    ProtocolMismatch,
    /// Request input failed the contract schema.
    SchemaMismatch,
    /// Request violates the contract outside its input schema.
    InvalidRequest,
    /// Request data classification exceeds the contract ceiling.
    ClassificationExceeded,
    /// Candidate set is empty or malformed.
    InvalidCandidates,
    /// Contract is unknown or retired.
    ContractUnavailable,
    /// Calibration required but unavailable.
    CalibrationRequired,
    /// Contract policy forbids automatic adoption.
    AutoAdoptionForbidden,
    /// Contract requires escalation.
    EscalatedByPolicy,
}

/// How the caller may use the recommendation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDisposition {
    /// Recorded for comparison only; the caller keeps its original behaviour.
    ShadowOnly,
    /// Recommendation may be adopted by the caller.
    AutoAdopted,
    /// Handed to the existing policy/approval path.
    DeferredToPolicy,
    /// Rejected by evaluation.
    Rejected,
}

/// Decision evaluation result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionEvaluation {
    /// True when the raw result passed all structural checks.
    pub schema_valid: bool,
    /// Calibration status used for the decision.
    pub calibration: CalibrationStatus,
    /// Identifier of the threshold profile applied, if any.
    pub threshold_profile: Option<String>,
    /// Reason codes explaining the outcome.
    pub reason_codes: Vec<ReasonCode>,
    /// Confidence after calibration, when available.
    pub calibrated_confidence: Option<f64>,
    /// Final outcome class.
    pub outcome: DecisionOutcome,
}

/// Calibration lookup result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CalibrationStatus {
    /// A valid calibration profile was applied.
    Calibrated {
        /// Profile identifier.
        profile_id: String,
        /// Labelled sample count the profile was fitted on.
        sample_count: u32,
        /// Fitted expected calibration error.
        ece: f64,
    },
    /// No profile for this task/provider/model version.
    Uncalibrated,
    /// A profile exists but has too few samples to claim calibration.
    InsufficientData {
        /// Samples available.
        sample_count: u32,
        /// Samples required by the contract.
        required: u32,
    },
    /// A profile exists but expired or saw distribution shift.
    Stale {
        /// Profile identifier.
        profile_id: String,
    },
}

/// Fallback action when a decision is not recommended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackAction {
    /// Continue with the existing LLM reasoning path, bypassing the decision hook.
    LlmReasoning,
    /// Use the runtime's deterministic candidate order.
    DeterministicOrder,
    /// Stay abstained.
    Abstain,
    /// Do nothing; propagate availability to the caller.
    None,
}

/// One immutable decision record for the journal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRecord {
    /// Unique id of this decision.
    pub decision_id: DecisionId,
    /// Request id.
    pub request_id: DecisionRequestId,
    /// Contract reference.
    pub contract: ContractRef,
    /// Decision type.
    pub decision_type: DecisionType,
    /// Correlation ids.
    pub correlation: Correlation,
    /// Redacted input summary (or digest when inputs are disabled).
    pub input_summary: Option<serde_json::Value>,
    /// Candidate ids only.
    pub candidate_ids: Vec<String>,
    /// Provider result, when one arrived.
    pub result: Option<ProviderResult>,
    /// Evaluation.
    pub evaluation: DecisionEvaluation,
    /// Caller-side policy disposition.
    pub disposition: PolicyDisposition,
    /// Fallback action, if any.
    pub fallback: Option<FallbackAction>,
    /// Workspace boundary the decision belongs to.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Principal the decision was made for.
    #[serde(default)]
    pub principal: Option<String>,
    /// Highest data classification present in the request.
    #[serde(default)]
    pub data_classification: DataClassification,
    /// Creation timestamp in milliseconds since the Unix epoch.
    pub created_at_ms: u64,
    /// Expiry timestamp in milliseconds since the Unix epoch.
    pub expires_at_ms: Option<u64>,
}

/// Decision subsystem error taxonomy.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum DecisionError {
    /// Contract definition or lookup failure.
    #[error("decision contract error: {0}")]
    Contract(String),
    /// Request validation failure.
    #[error("invalid decision request: {0}")]
    InvalidRequest(String),
    /// Configuration was explicitly enabled but is invalid.
    #[error("invalid decision configuration: {0}")]
    Config(String),
    /// Provider-level failure.
    #[error("decision provider `{provider}` failed: {reason}")]
    Provider {
        /// Provider id, or `router` when no provider was selected.
        provider: String,
        /// Failure detail.
        reason: String,
    },
    /// Deadline exceeded.
    #[error("decision provider timed out")]
    Timeout,
    /// Request cancelled.
    #[error("decision request cancelled")]
    Cancelled,
    /// Budget ceiling rejected the request.
    #[error("decision budget exceeded")]
    BudgetExceeded,
    /// Result validation failed.
    #[error("decision result invalid: {0}")]
    InvalidResult(String),
    /// Calibration/evaluation failure.
    #[error("decision evaluation error: {0}")]
    Evaluation(String),
}

impl DecisionError {
    /// Stable machine-readable code for the error class.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Contract(_) => "contract",
            Self::InvalidRequest(_) => "invalid_request",
            Self::Config(_) => "config",
            Self::Provider { .. } => "provider",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::BudgetExceeded => "budget_exceeded",
            Self::InvalidResult(_) => "invalid_result",
            Self::Evaluation(_) => "evaluation",
        }
    }
}
