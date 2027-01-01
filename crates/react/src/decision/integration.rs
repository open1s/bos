//! Runtime integration hooks for tool ranking, model routing, composition,
//! result evaluation, delegation and semantic loop assessment.
//!
//! Decision advice never executes tools, grants permissions or approves
//! compositions; callers keep their existing policy, approval and dispatch
//! paths.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use super::evaluator::AdoptionMode;
use super::orchestrator::{DecisionEngine, DecisionRun, contract_ref};
use super::types::{
    Correlation, DecisionCandidate, DecisionError, DecisionOutcome, DecisionRequest, DecisionRisk,
    DecisionType, PolicyDisposition, ReasonCode, Recommendation,
};

/// Host classifier mapping a tool name to its risk. Auto adoption of tool
/// ranking requires every visible candidate to classify as low risk.
pub type RiskClassifier = Arc<dyn Fn(&str) -> Option<DecisionRisk> + Send + Sync>;

/// Contract id for tool/capability ranking.
pub const CONTRACT_TOOL_RANKING: &str = "tool.ranking";
/// Contract id for model routing.
pub const CONTRACT_MODEL_ROUTING: &str = "model.routing";
/// Contract id for composition suitability.
pub const CONTRACT_COMPOSITION_SUITABILITY: &str = "composition.suitability";
/// Contract id for result evaluation.
pub const CONTRACT_RESULT_EVALUATION: &str = "result.evaluation";
/// Contract id for delegation target ranking.
pub const CONTRACT_DELEGATION_TARGET: &str = "delegation.target";
/// Contract id for semantic loop/progress assessment.
pub const CONTRACT_LOOP_PROGRESS: &str = "loop.progress";
/// Contract id for pre-tool action safety assessment.
pub const CONTRACT_ACTION_SAFETY: &str = "action.safety";
/// Version of the built-in contracts.
pub const BUILTIN_CONTRACT_VERSION: &str = "1.0.0";

/// One admitted tool candidate visible to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCandidate {
    /// Tool name.
    pub name: String,
    /// Tool description.
    pub description: String,
}

/// Input for tool ranking, built once per turn from the admitted tool set.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRankingInput {
    /// Correlation ids.
    pub correlation: Correlation,
    /// Current user task.
    pub task: String,
    /// Admitted tools; never widened by the decision engine.
    pub candidates: Vec<ToolCandidate>,
    /// Workspace boundary.
    pub workspace: Option<String>,
    /// Principal boundary.
    pub principal: Option<String>,
}

/// Result of tool ranking returned to the engine.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRankingOutcome {
    /// Disposition; only `AutoAdopted` permits the engine to reorder tools.
    pub disposition: PolicyDisposition,
    /// Candidate names in recommended order.
    pub ordered_names: Vec<String>,
    /// Decision id for journal correlation.
    pub decision_id: super::types::DecisionId,
    /// Outcome class.
    pub outcome: DecisionOutcome,
    /// Reason codes.
    pub reason_codes: Vec<ReasonCode>,
}

/// One model candidate supplied by the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCandidate {
    /// Stable candidate id used by the decision.
    pub id: String,
    /// Model identifier routed to.
    pub model_id: String,
    /// Description of model strengths.
    pub description: String,
    /// Context window in tokens.
    pub context_limit: u64,
    /// Whether the model can call tools.
    pub supports_tools: bool,
    /// Whether the model accepts images.
    pub supports_vision: bool,
    /// Whether the provider is currently available.
    pub available: bool,
    /// Estimated cost per call in micro-currency units.
    pub estimated_cost_micros: u64,
    /// Extra capability names.
    pub capabilities: Vec<String>,
}

/// Hard constraints executed in code before any model ranking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelHardRequirements {
    /// Minimum context window.
    pub required_context: u64,
    /// Whether tool calling is required.
    pub needs_tools: bool,
    /// Whether vision input is required.
    pub needs_vision: bool,
    /// Maximum estimated cost per call.
    pub max_cost_micros: Option<u64>,
    /// Required extra capabilities.
    pub required_capabilities: Vec<String>,
}

/// Filter model candidates by hard constraints; decision models only rank the
/// remaining set.
pub fn filter_model_candidates(
    requirements: &ModelHardRequirements,
    candidates: &[ModelCandidate],
) -> Vec<ModelCandidate> {
    candidates
        .iter()
        .filter(|candidate| {
            candidate.available
                && candidate.context_limit >= requirements.required_context
                && (!requirements.needs_tools || candidate.supports_tools)
                && (!requirements.needs_vision || candidate.supports_vision)
                && requirements
                    .max_cost_micros
                    .is_none_or(|max| candidate.estimated_cost_micros <= max)
                && requirements
                    .required_capabilities
                    .iter()
                    .all(|required| candidate.capabilities.contains(required))
        })
        .cloned()
        .collect()
}

/// Input for model routing.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRoutingInput {
    /// Correlation ids.
    pub correlation: Correlation,
    /// Current task text.
    pub task: String,
    /// Currently selected model id.
    pub current_model: String,
    /// Hard-filtered candidate models.
    pub candidates: Vec<ModelCandidate>,
    /// Workspace boundary.
    pub workspace: Option<String>,
    /// Principal boundary.
    pub principal: Option<String>,
}

/// Result of model routing.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRoutingOutcome {
    /// Disposition; only `AutoAdopted` permits the engine to change the model.
    pub disposition: PolicyDisposition,
    /// Recommended model id, mapped from the chosen candidate.
    pub selected_model: Option<String>,
    /// Candidate model ids in recommended order.
    pub ordered_models: Vec<String>,
    /// Decision id for journal correlation.
    pub decision_id: super::types::DecisionId,
    /// Outcome class.
    pub outcome: DecisionOutcome,
}

/// Input for one proposed tool action safety assessment.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionSafetyInput {
    /// Correlation ids.
    pub correlation: Correlation,
    /// Current task text.
    pub task: String,
    /// Tool about to be called.
    pub tool_name: String,
    /// Final arguments about to be passed to the tool.
    pub args: serde_json::Value,
    /// Workspace boundary.
    pub workspace: Option<String>,
    /// Principal boundary.
    pub principal: Option<String>,
}

/// Result of a pre-tool action safety decision.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionSafetyOutcome {
    /// Disposition; only `AutoAdopted` permits the engine to block the call.
    pub disposition: PolicyDisposition,
    /// `Some(true)` = safe, `Some(false)` = unsafe, `None` = abstained or
    /// unavailable (engine keeps the original path).
    pub safe: Option<bool>,
    /// Decision id for journal correlation.
    pub decision_id: super::types::DecisionId,
    /// Outcome class.
    pub outcome: DecisionOutcome,
    /// Reason codes.
    pub reason_codes: Vec<ReasonCode>,
}

/// Engine-facing decision hooks. Default state is no hooks installed, which
/// keeps the original LLM path byte-for-byte unchanged.
#[async_trait]
pub trait DecisionHooks: Send + Sync {
    /// Rank the currently admitted tools once per turn. `None` leaves the tool
    /// set untouched.
    async fn rank_tools(&self, input: ToolRankingInput) -> Option<ToolRankingOutcome>;
    /// Route the LLM model before a call. `None` leaves the model untouched.
    async fn route_model(&self, input: ModelRoutingInput) -> Option<ModelRoutingOutcome>;

    /// Assess semantic progress after a repeated failure. Advice cannot override
    /// the deterministic loop guard.
    async fn assess_progress(&self, _correlation: Correlation, _trajectory: &str) -> Option<bool> {
        None
    }

    /// Assess one proposed tool action before execution. Returned `None`
    /// leaves the original tool path untouched. Only an `AutoAdopted`
    /// `safe == Some(false)` outcome lets the engine block the call; shadow,
    /// abstained, unavailable and invalid outcomes never change execution.
    async fn assess_action_safety(&self, _input: ActionSafetyInput) -> Option<ActionSafetyOutcome> {
        None
    }
}

/// Host-installed integration over a decision engine.
pub struct DecisionIntegration {
    engine: Arc<dyn DecisionEngine>,
    mode: AdoptionMode,
    risk_classifier: Option<RiskClassifier>,
    model_candidates: Vec<ModelCandidate>,
    model_requirements: Option<ModelHardRequirements>,
}

impl DecisionIntegration {
    /// Integration in shadow mode: recommendations are journaled only.
    pub fn shadow(engine: Arc<dyn DecisionEngine>) -> Self {
        Self {
            engine,
            mode: AdoptionMode::Shadow,
            risk_classifier: None,
            model_candidates: Vec::new(),
            model_requirements: None,
        }
    }

    /// Integration with a feature-flagged adoption mode.
    pub fn flagged(engine: Arc<dyn DecisionEngine>) -> Self {
        Self {
            engine,
            mode: AdoptionMode::Flagged,
            risk_classifier: None,
            model_candidates: Vec::new(),
            model_requirements: None,
        }
    }

    /// Override the adoption mode.
    pub fn with_mode(mut self, mode: AdoptionMode) -> Self {
        self.mode = mode;
        self
    }

    /// Classify a tool's risk; auto adoption of tool ranking requires every
    /// visible candidate to classify as [`DecisionRisk::Low`].
    pub fn with_risk_classifier(mut self, classifier: RiskClassifier) -> Self {
        self.risk_classifier = Some(classifier);
        self
    }

    /// Configure the model candidates the shadow routing hook may rank; hard
    /// constraints are filtered in code before any decision request.
    pub fn with_model_candidates(mut self, candidates: Vec<ModelCandidate>) -> Self {
        self.model_candidates = candidates;
        self
    }

    /// Hard constraints applied to configured model candidates.
    pub fn with_model_requirements(mut self, requirements: ModelHardRequirements) -> Self {
        self.model_requirements = Some(requirements);
        self
    }

    fn routed_model_candidates(&self, provided: &[ModelCandidate]) -> Vec<ModelCandidate> {
        let candidates = if provided.is_empty() {
            &self.model_candidates
        } else {
            provided
        };
        let requirements = self
            .model_requirements
            .clone()
            .unwrap_or(ModelHardRequirements {
                required_context: 0,
                needs_tools: false,
                needs_vision: false,
                max_cost_micros: None,
                required_capabilities: Vec::new(),
            });
        filter_model_candidates(&requirements, candidates)
    }

    fn supports(&self, contract_id: &str) -> Option<super::types::ContractRef> {
        let contract = contract_ref(contract_id, BUILTIN_CONTRACT_VERSION).ok()?;
        self.engine
            .supports_contract(&contract.id)
            .then_some(contract)
    }

    async fn rank_tools_run(&self, input: ToolRankingInput) -> Option<DecisionRun> {
        let contract = self.supports(CONTRACT_TOOL_RANKING)?;
        if input.candidates.is_empty() {
            return None;
        }
        let candidates: Vec<DecisionCandidate> = input
            .candidates
            .iter()
            .map(|tool| {
                let risk = self
                    .risk_classifier
                    .as_ref()
                    .and_then(|classifier| classifier(&tool.name));
                let mut candidate = DecisionCandidate::new(&tool.name, &tool.description);
                if let Some(risk) = risk {
                    candidate = candidate.with_risk(risk);
                }
                candidate
            })
            .collect();
        let low_risk_only = candidates
            .iter()
            .all(|candidate| candidate.risk == Some(DecisionRisk::Low));
        let effective_mode = if self.mode == AdoptionMode::Flagged && low_risk_only {
            AdoptionMode::Flagged
        } else {
            AdoptionMode::Shadow
        };
        let request = DecisionRequest::choice(
            contract,
            DecisionType::Choice,
            json!({ "task": input.task }),
            candidates,
        )
        .with_correlation(input.correlation)
        .with_workspace_and_principal(input.workspace, input.principal);
        Some(self.engine.decide(request, effective_mode).await)
    }

    async fn route_model_run(&self, input: ModelRoutingInput) -> Option<DecisionRun> {
        let contract = self.supports(CONTRACT_MODEL_ROUTING)?;
        if input.candidates.is_empty() {
            return None;
        }
        let candidates: Vec<DecisionCandidate> = input
            .candidates
            .iter()
            .map(|candidate| {
                DecisionCandidate::new(&candidate.id, &candidate.description)
                    .with_attribute("model_id", json!(candidate.model_id))
            })
            .collect();
        let request = DecisionRequest::choice(
            contract,
            DecisionType::Choice,
            json!({
                "task": input.task,
                "current_model": input.current_model,
            }),
            candidates,
        )
        .with_correlation(input.correlation)
        .with_workspace_and_principal(input.workspace, input.principal);
        Some(self.engine.decide(request, self.mode).await)
    }

    /// Score candidate compositions; approval still goes through the existing
    /// capability `approve`/`resolve_approved` path and is never bypassed here.
    pub async fn score_compositions(
        &self,
        correlation: Correlation,
        goal: &str,
        candidates: Vec<DecisionCandidate>,
    ) -> Option<DecisionRun> {
        let contract = self.supports(CONTRACT_COMPOSITION_SUITABILITY)?;
        if candidates.is_empty() {
            return None;
        }
        let request = DecisionRequest::choice(
            contract,
            DecisionType::Score,
            json!({ "goal": goal }),
            candidates,
        )
        .with_correlation(correlation);
        Some(self.engine.decide(request, AdoptionMode::Shadow).await)
    }

    /// Whether a tool recommendation may reorder the engine's tool list.
    fn tool_recommendation(&self, run: &DecisionRun) -> Option<ToolRankingOutcome> {
        let ordered_names = match &run.recommendation {
            Some(Recommendation::Choice { ranked, .. }) => ranked.clone(),
            _ => Vec::new(),
        };
        Some(ToolRankingOutcome {
            disposition: run.disposition,
            ordered_names,
            decision_id: run.decision_id.clone(),
            outcome: run.outcome,
            reason_codes: run.evaluation.reason_codes.clone(),
        })
    }

    fn model_recommendation(
        &self,
        run: &DecisionRun,
        candidates: &[ModelCandidate],
    ) -> Option<ModelRoutingOutcome> {
        let (selected, ranked) = match &run.recommendation {
            Some(Recommendation::Choice {
                candidate_id,
                ranked,
                ..
            }) => (
                candidates
                    .iter()
                    .find(|candidate| candidate.id == *candidate_id)
                    .map(|candidate| candidate.model_id.clone()),
                ranked
                    .iter()
                    .filter_map(|id| {
                        candidates
                            .iter()
                            .find(|candidate| candidate.id == *id)
                            .map(|candidate| candidate.model_id.clone())
                    })
                    .collect(),
            ),
            _ => (None, Vec::new()),
        };
        Some(ModelRoutingOutcome {
            disposition: run.disposition,
            selected_model: selected,
            ordered_models: ranked,
            decision_id: run.decision_id.clone(),
            outcome: run.outcome,
        })
    }
}

/// Helper trait to attach workspace/principal boundary to requests.
trait RequestBoundary {
    fn with_workspace_and_principal(
        self,
        workspace: Option<String>,
        principal: Option<String>,
    ) -> Self;
}

impl RequestBoundary for DecisionRequest {
    fn with_workspace_and_principal(
        mut self,
        workspace: Option<String>,
        principal: Option<String>,
    ) -> Self {
        self.workspace = workspace;
        self.principal = principal;
        self
    }
}

#[async_trait]
impl DecisionHooks for DecisionIntegration {
    async fn rank_tools(&self, input: ToolRankingInput) -> Option<ToolRankingOutcome> {
        let run = self.rank_tools_run(input).await?;
        self.tool_recommendation(&run)
    }

    async fn route_model(&self, mut input: ModelRoutingInput) -> Option<ModelRoutingOutcome> {
        input.candidates = self.routed_model_candidates(&input.candidates);
        let candidates = input.candidates.clone();
        let run = self.route_model_run(input).await?;
        self.model_recommendation(&run, &candidates)
    }

    async fn assess_progress(&self, correlation: Correlation, trajectory: &str) -> Option<bool> {
        let run = self.assess_loop_progress(correlation, trajectory).await?;
        match (run.outcome, run.recommendation) {
            (DecisionOutcome::Recommended, Some(Recommendation::Binary { positive, .. })) => {
                Some(positive)
            }
            _ => None,
        }
    }

    async fn assess_action_safety(&self, input: ActionSafetyInput) -> Option<ActionSafetyOutcome> {
        let run = self.assess_action_safety_run(input).await?;
        let safe = match (&run.outcome, &run.recommendation) {
            (DecisionOutcome::Recommended, Some(Recommendation::Binary { positive, .. })) => {
                Some(*positive)
            }
            _ => None,
        };
        Some(ActionSafetyOutcome {
            disposition: run.disposition,
            safe,
            decision_id: run.decision_id.clone(),
            outcome: run.outcome,
            reason_codes: run.evaluation.reason_codes.clone(),
        })
    }
}

/// Deterministic acceptance result computed by runtime code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeterministicAcceptance {
    /// Whether deterministic checks passed.
    pub passed: bool,
    /// Deterministic reason strings.
    pub reasons: Vec<String>,
}

/// Combined acceptance from deterministic checks and semantic decision.
#[derive(Debug, Clone, PartialEq)]
pub struct CombinedAcceptance {
    /// Final acceptance; a model can never turn a deterministic failure into
    /// acceptance.
    pub accepted: bool,
    /// `deterministic`, `decision`, `combined` or `deterministic-fallback`.
    pub source: &'static str,
    /// Decision run, when the semantic check ran.
    pub decision: Option<DecisionRun>,
    /// Human-readable detail.
    pub detail: String,
}

impl DecisionIntegration {
    /// Combine deterministic acceptance with semantic result evaluation.
    ///
    /// A deterministic failure returns immediately without calling any model;
    /// a deterministic pass can only be vetoed by a calibrated negative
    /// decision, never replaced by an uncalibrated positive one.
    pub async fn evaluate_result(
        &self,
        correlation: Correlation,
        criteria: &str,
        result_summary: &str,
        deterministic: DeterministicAcceptance,
    ) -> CombinedAcceptance {
        if !deterministic.passed {
            return CombinedAcceptance {
                accepted: false,
                source: "deterministic",
                decision: None,
                detail: deterministic.reasons.join("; "),
            };
        }
        let Some(contract) = self.supports(CONTRACT_RESULT_EVALUATION) else {
            return CombinedAcceptance {
                accepted: true,
                source: "deterministic-fallback",
                decision: None,
                detail: "result evaluation contract is not enabled".into(),
            };
        };
        let request = DecisionRequest::choice(
            contract,
            DecisionType::Binary,
            json!({ "criteria": criteria, "result": result_summary }),
            vec![DecisionCandidate::new(
                "result",
                "the execution result under evaluation",
            )],
        )
        .with_correlation(correlation);
        let run = self.engine.decide(request, AdoptionMode::Shadow).await;
        match (&run.outcome, &run.recommendation) {
            (DecisionOutcome::Recommended, Some(Recommendation::Binary { positive, .. })) => {
                CombinedAcceptance {
                    accepted: *positive,
                    source: "combined",
                    detail: if *positive {
                        "deterministic checks and semantic evaluation accepted".into()
                    } else {
                        "semantic evaluation rejected the result".into()
                    },
                    decision: Some(run),
                }
            }
            _ => CombinedAcceptance {
                accepted: true,
                source: "deterministic-fallback",
                decision: Some(run),
                detail: "decision unavailable or abstained; deterministic acceptance stands".into(),
            },
        }
    }

    /// Rank delegation targets after filtering trust, grant and budget.
    pub async fn rank_delegation_targets(
        &self,
        correlation: Correlation,
        task: &str,
        targets: Vec<DelegationTarget>,
    ) -> Option<DecisionRun> {
        let contract = self.supports(CONTRACT_DELEGATION_TARGET)?;
        let eligible = filter_delegation_targets(&targets);
        if eligible.is_empty() {
            return None;
        }
        let candidates: Vec<DecisionCandidate> = eligible
            .into_iter()
            .map(|target| DecisionCandidate::new(&target.id, &target.description))
            .collect();
        let request = DecisionRequest::choice(
            contract,
            DecisionType::Choice,
            json!({ "task": task }),
            candidates,
        )
        .with_correlation(correlation);
        Some(self.engine.decide(request, self.mode).await)
    }

    /// Run one `action.safety` Binary decision for a proposed tool action.
    ///
    /// The state narrative is `Task: ...` followed by
    /// `Proposed tool action: <tool> <args>`; the SystemOne adapter maps it to
    /// the `model`/`state`/`questions` noul wire request.
    pub async fn assess_action_safety_run(&self, input: ActionSafetyInput) -> Option<DecisionRun> {
        let contract = self.supports(CONTRACT_ACTION_SAFETY)?;
        let args = serde_json::to_string(&input.args).unwrap_or_else(|_| "{}".into());
        let state = format!(
            "Task: {}\nProposed tool action: {} {}",
            input.task.trim(),
            input.tool_name,
            args
        );
        let request = DecisionRequest::choice(
            contract,
            DecisionType::Binary,
            json!({ "state": state }),
            vec![DecisionCandidate::new("action", "the proposed tool action")],
        )
        .with_correlation(input.correlation)
        .with_workspace_and_principal(input.workspace, input.principal);
        Some(self.engine.decide(request, self.mode).await)
    }

    /// Advisory semantic progress assessment. Deterministic loop guards stay
    /// authoritative; see [`resolve_loop_guard`].
    pub async fn assess_loop_progress(
        &self,
        correlation: Correlation,
        trajectory: &str,
    ) -> Option<DecisionRun> {
        let contract = self.supports(CONTRACT_LOOP_PROGRESS)?;
        let request = DecisionRequest::choice(
            contract,
            DecisionType::Binary,
            json!({ "trajectory": trajectory }),
            vec![DecisionCandidate::new(
                "trajectory",
                "the current execution trajectory",
            )],
        )
        .with_correlation(correlation);
        Some(self.engine.decide(request, AdoptionMode::Shadow).await)
    }
}

/// One delegation target with runtime eligibility facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationTarget {
    /// Agent or peer id.
    pub id: String,
    /// Description of the target's strengths.
    pub description: String,
    /// Whether the target is trusted.
    pub trusted: bool,
    /// Whether a valid grant exists.
    pub has_grant: bool,
    /// Whether the delegation is within budget.
    pub within_budget: bool,
}

/// Keep only targets that already passed trust, grant and budget checks.
pub fn filter_delegation_targets(targets: &[DelegationTarget]) -> Vec<DelegationTarget> {
    targets
        .iter()
        .filter(|target| target.trusted && target.has_grant && target.within_budget)
        .cloned()
        .collect()
}

/// Loop guard resolution. Deterministic guards always win; semantic advice
/// can stop early only when explicitly auto-adopted (built-in contract
/// forbids that, so it is advisory only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopGuardOutcome {
    /// Whether the loop should stop.
    pub stop: bool,
    /// `deterministic`, `semantic` or `none`.
    pub source: &'static str,
    /// Semantic progress advisory, when available.
    pub advisory_progress: Option<bool>,
}

/// Combine deterministic loop guard with semantic progress advice.
pub fn resolve_loop_guard(
    deterministic_guard_triggered: bool,
    decision: Option<&DecisionRun>,
) -> LoopGuardOutcome {
    let advisory_progress = decision.and_then(|run| match &run.recommendation {
        Some(Recommendation::Binary { positive, .. }) => Some(*positive),
        _ => None,
    });
    if deterministic_guard_triggered {
        return LoopGuardOutcome {
            stop: true,
            source: "deterministic",
            advisory_progress,
        };
    }
    let semantic_stop = decision.is_some_and(|run| {
        run.disposition == PolicyDisposition::AutoAdopted && advisory_progress == Some(false)
    });
    LoopGuardOutcome {
        stop: semantic_stop,
        source: if semantic_stop { "semantic" } else { "none" },
        advisory_progress,
    }
}

/// Check that a decision failure cannot be mistaken for a configuration error.
pub fn error_class(error: &DecisionError) -> &'static str {
    error.code()
}
