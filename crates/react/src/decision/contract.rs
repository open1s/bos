//! Versioned decision contracts and their lifecycle.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::types::{
    ContractRef, DataClassification, DecisionCandidate, DecisionContractId,
    DecisionContractVersion, DecisionError, DecisionRequest, DecisionType, FallbackAction,
};

/// How provider scores must be interpreted for a contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScoreSemantics {
    /// A probability distribution over candidates summing to 1.
    Probability,
    /// A bounded ordinal score, not a probability.
    BoundedScore {
        /// Minimum allowed score.
        min: f64,
        /// Maximum allowed score.
        max: f64,
    },
    /// A ranking only; scores and probabilities must not be invented.
    RankOnly,
    /// Binary yes/no with a score in `[0, 1]` toward the positive class.
    BinaryProbability,
}

/// One rubric item describing what the decision should weigh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RubricItem {
    /// Short criterion name.
    pub criterion: String,
    /// Explanation for model providers; never used as evidence.
    pub description: String,
}

/// Error cost class; drives escalation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCost {
    /// Cheap to be wrong.
    Low,
    /// Moderate impact.
    Medium,
    /// Expensive to be wrong.
    High,
    /// Safety- or security-critical.
    Critical,
}

/// Abstention policy for a contract.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AbstentionPolicy {
    /// Minimum calibrated confidence to recommend.
    pub min_confidence: Option<f64>,
    /// Refuse to recommend without a valid calibration profile.
    pub require_calibration: bool,
    /// Escalate instead of falling back when confidence is low.
    pub escalate_on_low_confidence: bool,
}

/// Contract-level policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractPolicy {
    /// Whether a caller may automatically adopt a recommendation.
    pub allows_auto_adoption: bool,
    /// Minimum labelled samples before a calibration profile may be used.
    pub min_evidence_samples: u32,
    /// Error cost class.
    pub error_cost: ErrorCost,
    /// Required provider capabilities.
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    /// Fallback action when no recommendation is produced.
    #[serde(default = "default_fallback")]
    pub fallback: FallbackAction,
    /// Abstention thresholds and rules.
    #[serde(default)]
    pub abstention: AbstentionPolicy,
    /// Optional provider allowlist.
    #[serde(default)]
    pub allowed_providers: Option<Vec<String>>,
    /// Maximum candidate count accepted.
    #[serde(default)]
    pub max_candidates: Option<usize>,
    /// Whether partial candidate results are acceptable.
    #[serde(default)]
    pub allow_partial: bool,
    /// Highest data classification the decision may process.
    #[serde(default)]
    pub max_data_classification: DataClassification,
}

fn default_fallback() -> FallbackAction {
    FallbackAction::LlmReasoning
}

/// A versioned decision contract.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionContract {
    /// Contract identifier.
    pub id: DecisionContractId,
    /// Exact version.
    pub version: DecisionContractVersion,
    /// Decision type this contract asks for.
    pub decision_type: DecisionType,
    /// Human-readable description.
    pub description: String,
    /// Optional JSON-schema subset validating the request input.
    #[serde(default)]
    pub input_schema: Option<Value>,
    /// Score semantics.
    pub score_semantics: ScoreSemantics,
    /// Rubric items.
    #[serde(default)]
    pub rubric: Vec<RubricItem>,
    /// Policy.
    pub policy: ContractPolicy,
}

/// Lifecycle state of a registered contract version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractStatus {
    /// Current and usable.
    Active,
    /// Still resolvable when named exactly, but callers should migrate.
    Deprecated,
    /// Rejected; lookups fail.
    Retired,
}

#[derive(Debug, Clone)]
struct RegisteredContract {
    contract: DecisionContract,
    status: ContractStatus,
}

/// In-memory registry of versioned contracts.
#[derive(Debug, Clone, Default)]
pub struct DecisionContractRegistry {
    contracts: BTreeMap<(DecisionContractId, DecisionContractVersion), RegisteredContract>,
}

impl DecisionContractRegistry {
    /// Empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new contract version; duplicate versions are rejected.
    pub fn register(&mut self, contract: DecisionContract) -> Result<(), DecisionError> {
        let key = (contract.id.clone(), contract.version);
        if self.contracts.contains_key(&key) {
            return Err(DecisionError::Contract(format!(
                "contract {} v{} already registered",
                contract.id, contract.version
            )));
        }
        self.validate_contract_shape(&contract)?;
        self.contracts.insert(
            key,
            RegisteredContract {
                contract,
                status: ContractStatus::Active,
            },
        );
        Ok(())
    }

    fn validate_contract_shape(&self, contract: &DecisionContract) -> Result<(), DecisionError> {
        if contract.description.trim().is_empty() {
            return Err(DecisionError::Contract(
                "contract description must not be empty".into(),
            ));
        }
        if let Some(root) = &contract.input_schema
            && !root.is_object()
        {
            return Err(DecisionError::Contract(
                "input_schema must be a JSON object".into(),
            ));
        }
        let compatible = match (contract.decision_type, &contract.score_semantics) {
            (DecisionType::Choice, ScoreSemantics::Probability)
            | (DecisionType::Choice, ScoreSemantics::RankOnly)
            | (DecisionType::Choice, ScoreSemantics::BoundedScore { .. }) => true,
            (DecisionType::Score, ScoreSemantics::BoundedScore { min, max }) => min < max,
            (DecisionType::Binary, ScoreSemantics::BinaryProbability) => true,
            _ => false,
        };
        if !compatible {
            return Err(DecisionError::Contract(
                "score semantics do not match the decision type".into(),
            ));
        }
        if let Some(min) = contract.policy.abstention.min_confidence
            && !(0.0..=1.0).contains(&min)
        {
            return Err(DecisionError::Contract(
                "abstention min_confidence must be within [0, 1]".into(),
            ));
        }
        Ok(())
    }

    /// Change a registered version's lifecycle status.
    pub fn set_status(
        &mut self,
        id: &DecisionContractId,
        version: DecisionContractVersion,
        status: ContractStatus,
    ) -> Result<(), DecisionError> {
        let entry = self
            .contracts
            .get_mut(&(id.clone(), version))
            .ok_or_else(|| {
                DecisionError::Contract(format!("contract {id} v{version} is not registered"))
            })?;
        entry.status = status;
        Ok(())
    }

    /// Look up an exact version; retired contracts are rejected.
    pub fn get(
        &self,
        id: &DecisionContractId,
        version: DecisionContractVersion,
    ) -> Result<&DecisionContract, DecisionError> {
        let entry = self.contracts.get(&(id.clone(), version)).ok_or_else(|| {
            DecisionError::Contract(format!("contract {id} v{version} is not registered"))
        })?;
        if entry.status == ContractStatus::Retired {
            return Err(DecisionError::Contract(format!(
                "contract {id} v{version} is retired"
            )));
        }
        Ok(&entry.contract)
    }

    /// Status of a registered contract version.
    pub fn status(
        &self,
        id: &DecisionContractId,
        version: DecisionContractVersion,
    ) -> Option<ContractStatus> {
        self.contracts
            .get(&(id.clone(), version))
            .map(|entry| entry.status)
    }

    /// Resolve a contract reference.
    pub fn resolve(&self, contract_ref: &ContractRef) -> Result<&DecisionContract, DecisionError> {
        self.get(&contract_ref.id, contract_ref.version)
    }

    /// All registered contracts, ordered by id and version.
    pub fn list(&self) -> Vec<DecisionContract> {
        self.contracts
            .values()
            .map(|entry| entry.contract.clone())
            .collect()
    }

    /// All registered versions of one contract id, ascending.
    pub fn versions(&self, id: &DecisionContractId) -> Vec<DecisionContractVersion> {
        self.contracts
            .keys()
            .filter(|(contract_id, _)| contract_id == id)
            .map(|(_, version)| *version)
            .collect()
    }
}

/// Validate a request against its contract's schema, type, candidates and
/// classification ceiling.
pub fn validate_request_against_contract(
    request: &DecisionRequest,
    contract: &DecisionContract,
) -> Result<(), DecisionError> {
    if request.decision_type != contract.decision_type {
        return Err(DecisionError::InvalidRequest(
            "request decision type does not match contract".into(),
        ));
    }
    if let Some(schema) = &contract.input_schema {
        validate_schema(&request.input, schema)
            .map_err(|reason| DecisionError::InvalidRequest(format!("input schema: {reason}")))?;
    }
    validate_candidates(&request.candidates, contract)?;
    for candidate in &request.candidates {
        if candidate.id.trim().is_empty() {
            return Err(DecisionError::InvalidRequest(
                "candidate id must not be empty".into(),
            ));
        }
    }
    let classification = request
        .data_classification
        .max(request.context.highest_classification());
    if classification > contract.policy.max_data_classification {
        return Err(DecisionError::InvalidRequest(
            "request data classification exceeds contract ceiling".into(),
        ));
    }
    Ok(())
}

/// Validate candidate cardinality and uniqueness.
pub fn validate_candidates(
    candidates: &[DecisionCandidate],
    contract: &DecisionContract,
) -> Result<(), DecisionError> {
    if candidates.is_empty() {
        return Err(DecisionError::InvalidRequest(
            "candidate set must not be empty".into(),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for candidate in candidates {
        if !seen.insert(candidate.id.as_str()) {
            return Err(DecisionError::InvalidRequest(format!(
                "duplicate candidate id `{}`",
                candidate.id
            )));
        }
    }
    if let Some(max) = contract.policy.max_candidates
        && candidates.len() > max
    {
        return Err(DecisionError::InvalidRequest(format!(
            "candidate count {} exceeds contract maximum {max}",
            candidates.len()
        )));
    }
    Ok(())
}

/// Validate a JSON value against the supported JSON-schema subset.
pub fn validate_schema(value: &Value, schema: &Value) -> Result<(), String> {
    let Some(schema_obj) = schema.as_object() else {
        return Err("schema must be an object".into());
    };
    if let Some(expected) = schema_obj.get("type").and_then(Value::as_str) {
        let ok = match expected {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            other => return Err(format!("unsupported schema type `{other}`")),
        };
        if !ok {
            return Err(format!("expected {expected}"));
        }
    }
    if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
        let Some(object) = value.as_object() else {
            return Err("required applies to objects".into());
        };
        for key in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(key) {
                return Err(format!("missing required property `{key}`"));
            }
        }
    }
    if let Some(properties) = schema_obj.get("properties").and_then(Value::as_object)
        && let Some(object) = value.as_object()
    {
        for (key, property_schema) in properties {
            if let Some(property_value) = object.get(key) {
                validate_schema(property_value, property_schema)
                    .map_err(|reason| format!("{key}: {reason}"))?;
            }
        }
        if schema_obj.get("additionalProperties") == Some(&Value::Bool(false)) {
            for key in object.keys() {
                if !properties.contains_key(key) {
                    return Err(format!("unexpected property `{key}`"));
                }
            }
        }
    }
    if let Some(items_schema) = schema_obj.get("items")
        && let Some(array) = value.as_array()
    {
        for (index, item) in array.iter().enumerate() {
            validate_schema(item, items_schema).map_err(|reason| format!("[{index}]: {reason}"))?;
        }
    }
    if let Some(enum_values) = schema_obj.get("enum").and_then(Value::as_array)
        && !enum_values.contains(value)
    {
        return Err("value not in enum".into());
    }
    if let (Some(minimum), Some(number)) = (
        schema_obj.get("minimum").and_then(Value::as_f64),
        value.as_f64(),
    ) && number < minimum
    {
        return Err(format!("value below minimum {minimum}"));
    }
    if let (Some(maximum), Some(number)) = (
        schema_obj.get("maximum").and_then(Value::as_f64),
        value.as_f64(),
    ) && number > maximum
    {
        return Err(format!("value above maximum {maximum}"));
    }
    Ok(())
}
