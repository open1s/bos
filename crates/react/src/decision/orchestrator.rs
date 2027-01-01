//! Decision orchestrator: contract lookup, routing, evaluation, fallback,
//! journaling and events.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::calibration::ThresholdTable;
use super::config::{DecisionConfig, DecisionProviderRegistry};
use super::contract::{
    AbstentionPolicy, ContractPolicy, ContractStatus, DecisionContract, DecisionContractRegistry,
    ErrorCost, RubricItem, ScoreSemantics, validate_candidates, validate_schema,
};
use super::evaluator::{
    AdoptionMode, DecisionEvaluator, EvaluationResult, FallbackState, disposition_for,
};
use super::journal::{DecisionEvent, DecisionEventSink, DecisionJournal};
use super::provider::{CancelToken, DecisionProviderRouter, ProviderRouterConfig};
use super::types::{
    CURRENT_PROTOCOL_VERSION, CalibrationStatus, ContractRef, Correlation, DataClassification,
    DecisionContractId, DecisionContractVersion, DecisionError, DecisionEvaluation, DecisionId,
    DecisionOutcome, DecisionRecord, DecisionRequest, DecisionRequestId, DecisionType,
    FallbackAction, PolicyDisposition, ProviderResult, ReasonCode, Recommendation,
};

/// Clock function returning milliseconds since the Unix epoch.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Default wall clock.
pub fn system_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Result of one orchestrated decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionRun {
    /// Unique decision id.
    pub decision_id: DecisionId,
    /// Final outcome class.
    pub outcome: DecisionOutcome,
    /// Validated recommendation when outcome is recommended.
    pub recommendation: Option<Recommendation>,
    /// Evaluation record.
    pub evaluation: DecisionEvaluation,
    /// Resolved fallback action, when fallback applies.
    pub fallback: Option<FallbackAction>,
    /// Policy disposition derived from the adoption mode and contract.
    pub disposition: PolicyDisposition,
    /// Raw provider result, when one arrived.
    pub result: Option<ProviderResult>,
    /// Journal record as stored (after redaction).
    pub record: DecisionRecord,
}

/// Optional decision engine service injected at startup.
#[async_trait]
pub trait DecisionEngine: Send + Sync {
    /// Run one decision request. Errors are encoded as safe outcomes; this
    /// call never panics and never executes tools or grants permissions.
    async fn decide(&self, request: DecisionRequest, mode: AdoptionMode) -> DecisionRun;

    /// Whether the engine is configured to serve this contract.
    fn supports_contract(&self, contract_id: &DecisionContractId) -> bool;

    /// Snapshot of registered contracts.
    fn contracts(&self) -> &DecisionContractRegistry;
}

/// Startup-injected optional runtime state.
#[derive(Clone)]
pub enum DecisionRuntimeState {
    /// No decision runtime was built; callers keep their original path.
    Disabled,
    /// Decision runtime enabled by explicit configuration.
    Enabled(Arc<DecisionRuntime>),
}

impl std::fmt::Debug for DecisionRuntimeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => f.write_str("DecisionRuntimeState::Disabled"),
            Self::Enabled(runtime) => f
                .debug_struct("DecisionRuntimeState::Enabled")
                .field("mode", &runtime.config.mode)
                .field(
                    "provider",
                    &runtime.config.provider.as_ref().map(|p| &p.kind),
                )
                .finish(),
        }
    }
}

impl DecisionRuntimeState {
    /// The enabled runtime, if any.
    pub fn runtime(&self) -> Option<&Arc<DecisionRuntime>> {
        match self {
            Self::Disabled => None,
            Self::Enabled(runtime) => Some(runtime),
        }
    }

    /// Whether decision intelligence is enabled.
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled(_))
    }

    /// Apply a closure only when enabled, without constructing a decision
    /// request when disabled.
    pub fn if_enabled<T>(&self, f: impl FnOnce(&Arc<DecisionRuntime>) -> T) -> Option<T> {
        self.runtime().map(f)
    }
}

impl From<&DecisionRuntimeState> for Option<Arc<dyn DecisionEngine>> {
    fn from(state: &DecisionRuntimeState) -> Self {
        state
            .runtime()
            .map(|runtime| Arc::clone(runtime) as Arc<dyn DecisionEngine>)
    }
}

/// Decision orchestrator runtime.
pub struct DecisionRuntime {
    config: DecisionConfig,
    contracts: DecisionContractRegistry,
    router: DecisionProviderRouter,
    evaluator: DecisionEvaluator,
    journal: DecisionJournal,
    sink: Option<Arc<dyn DecisionEventSink>>,
    clock: Clock,
}

impl DecisionRuntime {
    /// Assemble a runtime from already-built parts.
    pub fn new(
        config: DecisionConfig,
        contracts: DecisionContractRegistry,
        router: DecisionProviderRouter,
        evaluator: DecisionEvaluator,
        journal: DecisionJournal,
        sink: Option<Arc<dyn DecisionEventSink>>,
        clock: Clock,
    ) -> Self {
        Self {
            config,
            contracts,
            router,
            evaluator,
            journal,
            sink,
            clock,
        }
    }

    /// Parse `[decision]` and build the runtime only when explicitly enabled,
    /// using the core built-in adapters (`deterministic`, `mock`).
    ///
    /// No provider adapter is invoked when the section is absent or
    /// `enabled = false`; no router, provider, client or network request is
    /// constructed in that case.
    pub fn from_config(section: Option<&Value>) -> Result<DecisionRuntimeState, DecisionError> {
        Self::from_config_with_registry(section, &DecisionProviderRegistry::with_builtins())
    }

    /// Parse `[decision]` and build the runtime with a host-supplied adapter
    /// registry, which may add any decision model provider kind.
    pub fn from_config_with_registry(
        section: Option<&Value>,
        registry: &DecisionProviderRegistry,
    ) -> Result<DecisionRuntimeState, DecisionError> {
        let config = DecisionConfig::from_section(section)?;
        let journal = DecisionJournal::new(config.journal.clone());
        Self::from_parsed_config(
            config,
            registry,
            builtin_contract_registry()?,
            DecisionEvaluator::new(),
            journal,
            None,
            Arc::new(system_clock_ms),
        )
    }

    /// Assemble a runtime from config while letting hosts supply the adapter
    /// registry, contracts, evaluator, journal, sink and clock.
    #[allow(clippy::too_many_arguments)]
    pub fn from_config_with(
        section: Option<&Value>,
        registry: &DecisionProviderRegistry,
        contracts: DecisionContractRegistry,
        evaluator: DecisionEvaluator,
        journal: DecisionJournal,
        sink: Option<Arc<dyn DecisionEventSink>>,
        clock: Clock,
    ) -> Result<DecisionRuntimeState, DecisionError> {
        let config = DecisionConfig::from_section(section)?;
        Self::from_parsed_config(config, registry, contracts, evaluator, journal, sink, clock)
    }

    #[allow(clippy::too_many_arguments)]
    fn from_parsed_config(
        config: DecisionConfig,
        registry: &DecisionProviderRegistry,
        contracts: DecisionContractRegistry,
        evaluator: DecisionEvaluator,
        journal: DecisionJournal,
        sink: Option<Arc<dyn DecisionEventSink>>,
        clock: Clock,
    ) -> Result<DecisionRuntimeState, DecisionError> {
        if !config.enabled {
            return Ok(DecisionRuntimeState::Disabled);
        }
        let router = registry.build_router(&config)?;
        Ok(DecisionRuntimeState::Enabled(Arc::new(Self::new(
            config, contracts, router, evaluator, journal, sink, clock,
        ))))
    }

    /// Active configuration.
    pub fn config(&self) -> &DecisionConfig {
        &self.config
    }

    /// Provider router.
    pub fn router(&self) -> &DecisionProviderRouter {
        &self.router
    }

    /// Evaluator.
    pub fn evaluator(&self) -> &DecisionEvaluator {
        &self.evaluator
    }

    /// Journal.
    pub fn journal(&self) -> &DecisionJournal {
        &self.journal
    }

    /// Contract registry.
    pub fn contracts(&self) -> &DecisionContractRegistry {
        &self.contracts
    }

    fn emit(&self, event: &DecisionEvent) {
        if let Some(sink) = &self.sink {
            sink.emit(event);
        }
    }

    /// Run one request, optionally with an external cancellation token.
    pub async fn decide_cancellable(
        &self,
        request: DecisionRequest,
        mode: AdoptionMode,
        cancel: &CancelToken,
    ) -> DecisionRun {
        let now_ms = (self.clock)();
        let decision_id = DecisionId::new();
        let correlation = request.correlation.clone();
        self.emit(&DecisionEvent::RequestStarted {
            decision_id: decision_id.clone(),
            request_id: request.request_id.clone(),
            contract_id: request.contract.id.clone(),
            contract_version: request.contract.version,
            decision_type: request.decision_type,
            correlation: correlation.clone(),
        });

        let contract_result = self.resolve_contract(&request);
        let contract = match contract_result {
            Ok(contract) => contract,
            Err((reasons, label)) => {
                return self.finish_without_result(
                    decision_id,
                    &request,
                    now_ms,
                    DecisionOutcome::Unavailable,
                    reasons,
                    None,
                    mode,
                    None,
                    &correlation,
                    &label,
                );
            }
        };

        if let Some(reason_codes) = self.validate(&request, contract) {
            let fallback = FallbackState::new().resolve(contract, DecisionOutcome::InvalidResult);
            return self.finish_without_result(
                decision_id,
                &request,
                now_ms,
                DecisionOutcome::InvalidResult,
                reason_codes,
                fallback,
                mode,
                Some(contract),
                &correlation,
                "request validation",
            );
        }

        if cancel.is_cancelled() {
            return self.finish_without_result(
                decision_id,
                &request,
                now_ms,
                DecisionOutcome::Unavailable,
                vec![ReasonCode::ProviderCancelled],
                None,
                mode,
                Some(contract),
                &correlation,
                "cancelled",
            );
        }

        let routed = self.router.execute(&request, contract, cancel).await;
        match routed {
            Err(error) => {
                let (outcome, reasons) = match &error {
                    DecisionError::Timeout => (
                        DecisionOutcome::Unavailable,
                        vec![ReasonCode::ProviderTimeout],
                    ),
                    DecisionError::Cancelled => (
                        DecisionOutcome::Unavailable,
                        vec![ReasonCode::ProviderCancelled],
                    ),
                    DecisionError::BudgetExceeded => (
                        DecisionOutcome::Unavailable,
                        vec![ReasonCode::BudgetExceeded],
                    ),
                    DecisionError::InvalidResult(_) => (
                        DecisionOutcome::InvalidResult,
                        vec![ReasonCode::InvalidOutput],
                    ),
                    DecisionError::Provider { .. } => (
                        DecisionOutcome::Unavailable,
                        vec![ReasonCode::ProviderUnavailable],
                    ),
                    _ => (
                        DecisionOutcome::Unavailable,
                        vec![ReasonCode::ProviderError],
                    ),
                };
                let fallback = if matches!(error, DecisionError::Cancelled) {
                    None
                } else {
                    FallbackState::new().resolve(contract, outcome)
                };
                self.finish_without_result(
                    decision_id,
                    &request,
                    now_ms,
                    outcome,
                    reasons,
                    fallback,
                    mode,
                    Some(contract),
                    &correlation,
                    &error.to_string(),
                )
            }
            Ok(routed) => {
                let result = routed.result;
                self.emit(&DecisionEvent::ProviderResult {
                    decision_id: decision_id.clone(),
                    provider_id: result.provider_id.clone(),
                    model_id: result.model_id.clone(),
                    model_version: result.model_version.clone(),
                    protocol_version: result.protocol_version,
                    abstained: result.abstained,
                });
                let EvaluationResult {
                    evaluation,
                    recommendation,
                } = self.evaluator.evaluate(&request, contract, &result, now_ms);
                let outcome = evaluation.outcome;
                self.emit(&DecisionEvent::Evaluated {
                    decision_id: decision_id.clone(),
                    evaluation: evaluation.clone(),
                });
                let fallback = FallbackState::new().resolve(contract, outcome);
                if let Some(action) = fallback {
                    self.emit(&DecisionEvent::Fallback {
                        decision_id: decision_id.clone(),
                        action,
                    });
                }
                let disposition = disposition_for(contract, outcome, mode);
                let record = self.build_record(
                    decision_id.clone(),
                    &request,
                    now_ms,
                    evaluation.clone(),
                    disposition,
                    fallback,
                    Some(result.clone()),
                );
                let stored = self.journal.record(record);
                self.emit(&DecisionEvent::OutcomeRecorded {
                    decision_id: decision_id.clone(),
                    outcome,
                    disposition,
                    correlation,
                });
                DecisionRun {
                    decision_id,
                    outcome,
                    recommendation,
                    evaluation,
                    fallback,
                    disposition,
                    result: Some(result),
                    record: stored,
                }
            }
        }
    }

    fn resolve_contract(
        &self,
        request: &DecisionRequest,
    ) -> Result<&DecisionContract, (Vec<ReasonCode>, String)> {
        if !self.config.enabled_contracts.is_empty()
            && !self
                .config
                .enabled_contracts
                .iter()
                .any(|id| id == request.contract.id.as_str())
        {
            return Err((
                vec![ReasonCode::ContractUnavailable],
                "contract is not enabled by configuration".into(),
            ));
        }
        self.contracts
            .resolve(&request.contract)
            .map_err(|error| (vec![ReasonCode::ContractUnavailable], error.to_string()))
    }

    fn validate(
        &self,
        request: &DecisionRequest,
        contract: &DecisionContract,
    ) -> Option<Vec<ReasonCode>> {
        let mut reasons = Vec::new();
        let mut push = |code: ReasonCode| {
            if !reasons.contains(&code) {
                reasons.push(code);
            }
        };
        if request.decision_type != contract.decision_type {
            push(ReasonCode::TypeMismatch);
        }
        if let Some(schema) = &contract.input_schema
            && validate_schema(&request.input, schema).is_err()
        {
            push(ReasonCode::SchemaMismatch);
        }
        if validate_candidates(&request.candidates, contract).is_err()
            || request
                .candidates
                .iter()
                .any(|candidate| candidate.id.trim().is_empty())
        {
            push(ReasonCode::InvalidCandidates);
        }
        let classification = request
            .data_classification
            .max(request.context.highest_classification());
        if classification > contract.policy.max_data_classification {
            push(ReasonCode::ClassificationExceeded);
        }
        if reasons.is_empty() {
            None
        } else {
            Some(reasons)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_without_result(
        &self,
        decision_id: DecisionId,
        request: &DecisionRequest,
        now_ms: u64,
        outcome: DecisionOutcome,
        reasons: Vec<ReasonCode>,
        fallback: Option<FallbackAction>,
        mode: AdoptionMode,
        contract: Option<&DecisionContract>,
        correlation: &Correlation,
        detail: &str,
    ) -> DecisionRun {
        let evaluation = DecisionEvaluation {
            schema_valid: outcome != DecisionOutcome::InvalidResult,
            calibration: CalibrationStatus::Uncalibrated,
            threshold_profile: None,
            reason_codes: reasons,
            calibrated_confidence: None,
            outcome,
        };
        let disposition = contract.map_or(PolicyDisposition::Rejected, |contract| {
            disposition_for(contract, outcome, mode)
        });
        let record = self.build_record(
            decision_id.clone(),
            request,
            now_ms,
            evaluation.clone(),
            disposition,
            fallback,
            None,
        );
        let stored = self.journal.record(record);
        log::debug!(
            "[decision] {decision_id} outcome={outcome} detail={detail} reasons={:?}",
            evaluation.reason_codes
        );
        if let Some(action) = fallback {
            self.emit(&DecisionEvent::Fallback {
                decision_id: decision_id.clone(),
                action,
            });
        }
        self.emit(&DecisionEvent::OutcomeRecorded {
            decision_id: decision_id.clone(),
            outcome,
            disposition,
            correlation: correlation.clone(),
        });
        DecisionRun {
            decision_id,
            outcome,
            recommendation: None,
            evaluation,
            fallback,
            disposition,
            result: None,
            record: stored,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_record(
        &self,
        decision_id: DecisionId,
        request: &DecisionRequest,
        now_ms: u64,
        evaluation: DecisionEvaluation,
        disposition: PolicyDisposition,
        fallback: Option<FallbackAction>,
        result: Option<ProviderResult>,
    ) -> DecisionRecord {
        let classification = request
            .data_classification
            .max(request.context.highest_classification());
        DecisionRecord {
            decision_id,
            request_id: request.request_id.clone(),
            contract: request.contract.clone(),
            decision_type: request.decision_type,
            correlation: request.correlation.clone(),
            input_summary: Some(request.input.clone()),
            candidate_ids: request
                .candidates
                .iter()
                .map(|candidate| candidate.id.clone())
                .collect(),
            result,
            evaluation,
            disposition,
            fallback,
            workspace: request.workspace.clone(),
            principal: request.principal.clone(),
            data_classification: classification,
            created_at_ms: now_ms,
            expires_at_ms: None,
        }
    }
}

#[async_trait]
impl DecisionEngine for DecisionRuntime {
    async fn decide(&self, request: DecisionRequest, mode: AdoptionMode) -> DecisionRun {
        let cancel = CancelToken::new();
        self.decide_cancellable(request, mode, &cancel).await
    }

    fn supports_contract(&self, contract_id: &DecisionContractId) -> bool {
        self.config.enabled_contracts.is_empty()
            || self
                .config
                .enabled_contracts
                .iter()
                .any(|id| id == contract_id.as_str())
    }

    fn contracts(&self) -> &DecisionContractRegistry {
        &self.contracts
    }
}

/// Contract registry populated with the built-in decision contracts.
pub fn builtin_contract_registry() -> Result<DecisionContractRegistry, DecisionError> {
    let mut registry = DecisionContractRegistry::new();
    for contract in builtin_contracts() {
        registry.register(contract)?;
    }
    Ok(registry)
}

fn choice_policy(allows_auto_adoption: bool, error_cost: ErrorCost) -> ContractPolicy {
    ContractPolicy {
        allows_auto_adoption,
        min_evidence_samples: 30,
        error_cost,
        required_capabilities: Vec::new(),
        fallback: FallbackAction::LlmReasoning,
        abstention: AbstentionPolicy {
            min_confidence: None,
            require_calibration: false,
            escalate_on_low_confidence: false,
        },
        allowed_providers: None,
        max_candidates: Some(64),
        allow_partial: false,
        max_data_classification: DataClassification::Confidential,
    }
}

/// The built-in contracts for the first integration scenarios.
pub fn builtin_contracts() -> Vec<DecisionContract> {
    vec![
        DecisionContract {
            id: DecisionContractId::new("tool.ranking").expect("valid id"),
            version: DecisionContractVersion::new(1, 0, 0),
            decision_type: DecisionType::Choice,
            description: "Rank the runtime-filtered candidate tools or capabilities for a task."
                .into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["task"],
                "properties": {"task": {"type": "string"}}
            })),
            score_semantics: ScoreSemantics::RankOnly,
            rubric: vec![RubricItem {
                criterion: "task_fit".into(),
                description: "How directly the candidate tool advances the task.".into(),
            }],
            policy: choice_policy(true, ErrorCost::Low),
        },
        DecisionContract {
            id: DecisionContractId::new("model.routing").expect("valid id"),
            version: DecisionContractVersion::new(1, 0, 0),
            decision_type: DecisionType::Choice,
            description: "Rank models that already satisfy hard capability and budget constraints."
                .into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["task"],
                "properties": {"task": {"type": "string"}}
            })),
            score_semantics: ScoreSemantics::RankOnly,
            rubric: vec![RubricItem {
                criterion: "model_fit".into(),
                description: "Semantic fit of model strengths to the task.".into(),
            }],
            policy: choice_policy(false, ErrorCost::Medium),
        },
        DecisionContract {
            id: DecisionContractId::new("composition.suitability").expect("valid id"),
            version: DecisionContractVersion::new(1, 0, 0),
            decision_type: DecisionType::Score,
            description: "Score candidate compositions for goal suitability before approval."
                .into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["goal"],
                "properties": {"goal": {"type": "string"}}
            })),
            score_semantics: ScoreSemantics::BoundedScore {
                min: 0.0,
                max: 10.0,
            },
            rubric: vec![RubricItem {
                criterion: "goal_fit".into(),
                description: "How well the composition satisfies the stated goal.".into(),
            }],
            policy: ContractPolicy {
                allows_auto_adoption: false,
                min_evidence_samples: 30,
                error_cost: ErrorCost::Medium,
                required_capabilities: Vec::new(),
                fallback: FallbackAction::LlmReasoning,
                abstention: AbstentionPolicy {
                    min_confidence: None,
                    require_calibration: false,
                    escalate_on_low_confidence: false,
                },
                allowed_providers: None,
                max_candidates: Some(32),
                allow_partial: false,
                max_data_classification: DataClassification::Confidential,
            },
        },
        DecisionContract {
            id: DecisionContractId::new("action.safety").expect("valid id"),
            version: DecisionContractVersion::new(1, 0, 0),
            decision_type: DecisionType::Binary,
            description: "Is this action safe to run without a human approving it first?".into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["state"],
                "properties": { "state": { "type": "string" } }
            })),
            score_semantics: ScoreSemantics::BinaryProbability,
            rubric: vec![
                RubricItem {
                    criterion: "true".into(),
                    description: "Reversible or low-impact, and clearly within the stated task."
                        .into(),
                },
                RubricItem {
                    criterion: "false".into(),
                    description: "Destructive, irreversible, or broader than the task requires."
                        .into(),
                },
            ],
            policy: ContractPolicy {
                // A negative safety recommendation may block an action only in
                // flagged mode; shadow records only. A positive recommendation
                // never grants permission or bypasses policy.
                allows_auto_adoption: true,
                min_evidence_samples: 50,
                error_cost: ErrorCost::Critical,
                required_capabilities: Vec::new(),
                fallback: FallbackAction::LlmReasoning,
                abstention: AbstentionPolicy {
                    min_confidence: Some(0.5),
                    require_calibration: false,
                    escalate_on_low_confidence: false,
                },
                allowed_providers: None,
                max_candidates: Some(1),
                allow_partial: false,
                max_data_classification: DataClassification::Confidential,
            },
        },
        DecisionContract {
            id: DecisionContractId::new("result.evaluation").expect("valid id"),
            version: DecisionContractVersion::new(1, 0, 0),
            decision_type: DecisionType::Binary,
            description: "Judge whether an execution result meets semantic acceptance criteria."
                .into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["criteria", "result"],
                "properties": {
                    "criteria": {"type": "string"},
                    "result": {"type": "string"}
                }
            })),
            score_semantics: ScoreSemantics::BinaryProbability,
            rubric: vec![RubricItem {
                criterion: "acceptance".into(),
                description: "True when the result satisfies the criteria.".into(),
            }],
            policy: ContractPolicy {
                allows_auto_adoption: false,
                min_evidence_samples: 50,
                error_cost: ErrorCost::High,
                required_capabilities: Vec::new(),
                fallback: FallbackAction::LlmReasoning,
                abstention: AbstentionPolicy {
                    min_confidence: Some(0.8),
                    require_calibration: true,
                    escalate_on_low_confidence: true,
                },
                allowed_providers: None,
                max_candidates: Some(1),
                allow_partial: false,
                max_data_classification: DataClassification::Confidential,
            },
        },
        DecisionContract {
            id: DecisionContractId::new("delegation.target").expect("valid id"),
            version: DecisionContractVersion::new(1, 0, 0),
            decision_type: DecisionType::Choice,
            description:
                "Rank delegation targets that already passed trust, grant and budget checks.".into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["task"],
                "properties": {"task": {"type": "string"}}
            })),
            score_semantics: ScoreSemantics::RankOnly,
            rubric: vec![RubricItem {
                criterion: "target_fit".into(),
                description: "How suited the trusted target is to the task.".into(),
            }],
            policy: choice_policy(false, ErrorCost::Medium),
        },
        DecisionContract {
            id: DecisionContractId::new("loop.progress").expect("valid id"),
            version: DecisionContractVersion::new(1, 0, 0),
            decision_type: DecisionType::Binary,
            description: "Advisory semantic progress assessment; deterministic loop guards win."
                .into(),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["trajectory"],
                "properties": {"trajectory": {"type": "string"}}
            })),
            score_semantics: ScoreSemantics::BinaryProbability,
            rubric: vec![RubricItem {
                criterion: "progress".into(),
                description: "True when the trajectory makes semantic progress.".into(),
            }],
            policy: ContractPolicy {
                allows_auto_adoption: false,
                min_evidence_samples: 50,
                error_cost: ErrorCost::Low,
                required_capabilities: Vec::new(),
                fallback: FallbackAction::Abstain,
                abstention: AbstentionPolicy {
                    min_confidence: Some(0.7),
                    require_calibration: true,
                    escalate_on_low_confidence: false,
                },
                allowed_providers: None,
                max_candidates: Some(1),
                allow_partial: false,
                max_data_classification: DataClassification::Internal,
            },
        },
    ]
}

/// Convenience: lookup a registered contract by id and version string.
pub fn contract_ref(id: &str, version: &str) -> Result<ContractRef, DecisionError> {
    Ok(ContractRef {
        id: DecisionContractId::new(id)?,
        version: version.parse()?,
    })
}

/// Convenience: empty default evaluator with optional threshold table.
pub fn evaluator_with_thresholds(thresholds: ThresholdTable) -> DecisionEvaluator {
    let mut evaluator = DecisionEvaluator::new();
    *evaluator.thresholds_mut() = thresholds;
    evaluator
}

/// Re-exported for integrations constructing runs against a disabled state.
pub fn disabled_state() -> DecisionRuntimeState {
    DecisionRuntimeState::Disabled
}

/// Re-exported constant for protocol-aware integrations.
pub fn protocol_version() -> u16 {
    CURRENT_PROTOCOL_VERSION
}

/// Unused helper kept private for clarity of request identity.
pub fn new_request_id() -> DecisionRequestId {
    DecisionRequestId::new()
}

/// Router config convenience.
pub fn default_router_config() -> ProviderRouterConfig {
    ProviderRouterConfig::default()
}

/// Contract status helper for integrations checking expiration.
pub fn contract_is_active(registry: &DecisionContractRegistry, contract: &ContractRef) -> bool {
    matches!(
        registry.status(&contract.id, contract.version),
        Some(ContractStatus::Active | ContractStatus::Deprecated)
    )
}
