//! Provider-neutral decision provider trait, routing and built-in providers.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use super::contract::{DecisionContract, ScoreSemantics};
use super::types::{
    BinaryOutput, CURRENT_PROTOCOL_VERSION, CandidateScore, ChoiceOutput, DataClassification,
    DecisionError, DecisionRequest, DecisionType, ProbabilityEntry, ProviderOutput, ProviderResult,
    ProviderUsage, ScoreOutput,
};

/// Capabilities a provider advertises during negotiation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCapabilities {
    /// Decision types the provider can answer.
    pub decision_types: Vec<DecisionType>,
    /// Maximum candidate count accepted; zero means no candidates (binary/score).
    pub max_candidates: usize,
    /// Whether the provider can emit an explicit probability distribution.
    pub supports_probabilities: bool,
    /// Whether the provider can emit a pure ranking.
    pub supports_rank_only: bool,
    /// Highest data classification the provider may receive.
    pub max_data_classification: DataClassification,
    /// Estimated latency in milliseconds for routing preference.
    pub estimated_latency_ms: u64,
    /// Estimated cost in micro-currency units for budget checks.
    pub estimated_cost_micros: u64,
    /// Additional named capabilities required by contracts.
    #[serde(default)]
    pub extra_capabilities: Vec<String>,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            decision_types: vec![DecisionType::Choice],
            max_candidates: 64,
            supports_probabilities: false,
            supports_rank_only: true,
            max_data_classification: DataClassification::Internal,
            estimated_latency_ms: 50,
            estimated_cost_micros: 0,
            extra_capabilities: Vec::new(),
        }
    }
}

impl ProviderCapabilities {
    /// Whether this provider can serve the request under the contract.
    pub fn supports(&self, request: &DecisionRequest, contract: &DecisionContract) -> bool {
        if !self.decision_types.contains(&request.decision_type) {
            return false;
        }
        if request.candidates.len() > self.max_candidates && self.max_candidates != 0 {
            return false;
        }
        if contract
            .policy
            .max_candidates
            .is_some_and(|max| request.candidates.len() > max)
        {
            return false;
        }
        match &contract.score_semantics {
            ScoreSemantics::Probability if !self.supports_probabilities => return false,
            ScoreSemantics::RankOnly if !self.supports_rank_only => return false,
            _ => {}
        }
        let classification = request
            .data_classification
            .max(request.context.highest_classification());
        if classification > self.max_data_classification {
            return false;
        }
        contract
            .policy
            .required_capabilities
            .iter()
            .all(|required| self.extra_capabilities.contains(required))
    }
}

/// Provider health as observed by the router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderHealth {
    /// Serving normally.
    Healthy,
    /// Serving with partial degradation.
    Degraded,
    /// Not usable; routing skips it.
    Unhealthy,
    /// Not probed yet.
    Unknown,
}

/// Provider failure taxonomy, isolated from LLM errors.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProviderError {
    /// Provider cannot serve right now.
    #[error("provider unavailable: {0}")]
    Unavailable(String),
    /// Provider exceeded its deadline.
    #[error("provider timed out")]
    Timeout,
    /// Request was cancelled.
    #[error("provider call cancelled")]
    Cancelled,
    /// Provider returned an unusable payload.
    #[error("malformed provider output: {0}")]
    Malformed(String),
    /// Provider spoke an unsupported protocol.
    #[error("provider protocol error: {0}")]
    Protocol(String),
    /// Budget ceiling rejected the call.
    #[error("provider budget exceeded: {0}")]
    BudgetExceeded(String),
    /// Provider internal failure.
    #[error("provider internal error: {0}")]
    Internal(String),
}

/// Cancellation token shared with an in-flight provider call.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    /// A fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark the request cancelled.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Return a cancellation error when cancelled.
    pub fn check(&self) -> Result<(), ProviderError> {
        if self.is_cancelled() {
            Err(ProviderError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Provider-neutral decision provider.
#[async_trait]
pub trait DecisionProvider: Send + Sync {
    /// Stable provider identifier.
    fn id(&self) -> &str;
    /// Model identifier.
    fn model_id(&self) -> &str;
    /// Model version.
    fn model_version(&self) -> &str;
    /// Advertised capabilities.
    fn capabilities(&self) -> ProviderCapabilities;
    /// Last known health.
    fn health(&self) -> ProviderHealth {
        ProviderHealth::Healthy
    }
    /// Produce a raw decision result.
    async fn decide(
        &self,
        request: &DecisionRequest,
        contract: &DecisionContract,
        cancel: &CancelToken,
    ) -> Result<ProviderResult, ProviderError>;
}

/// Routing configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRouterConfig {
    /// Deadline applied when a request carries none.
    pub default_deadline_ms: u64,
    /// Maximum providers tried for one request; zero means one per provider.
    pub max_attempts: usize,
}

impl Default for ProviderRouterConfig {
    fn default() -> Self {
        Self {
            default_deadline_ms: 10_000,
            max_attempts: 0,
        }
    }
}

/// Snapshot of providers pinned for one in-flight request.
pub struct ProviderSnapshot {
    generation: u64,
    providers: Vec<Arc<dyn DecisionProvider>>,
}

impl ProviderSnapshot {
    /// Generation number of the snapshot.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Provider ids in the snapshot.
    pub fn provider_ids(&self) -> Vec<String> {
        self.providers
            .iter()
            .map(|provider| provider.id().to_string())
            .collect()
    }
}

/// Result of a successful routed call.
#[derive(Debug, Clone)]
pub struct RoutedResult {
    /// Raw provider result.
    pub result: ProviderResult,
    /// Snapshot generation used.
    pub generation: u64,
    /// Number of provider attempts, including the successful one.
    pub attempts: usize,
}

/// Selects a provider by capability, classification, health, budget and
/// latency; pins a snapshot so replacement/unload never disturbs in-flight work.
pub struct DecisionProviderRouter {
    providers: RwLock<Arc<SnapshotInner>>,
    generation: AtomicU64,
    config: ProviderRouterConfig,
    attempts_total: AtomicUsize,
}

struct SnapshotInner {
    generation: u64,
    providers: Vec<Arc<dyn DecisionProvider>>,
}

impl DecisionProviderRouter {
    /// Build a router over the given providers.
    pub fn new(providers: Vec<Arc<dyn DecisionProvider>>, config: ProviderRouterConfig) -> Self {
        let generation = 1;
        Self {
            providers: RwLock::new(Arc::new(SnapshotInner {
                generation,
                providers,
            })),
            generation: AtomicU64::new(generation),
            config,
            attempts_total: AtomicUsize::new(0),
        }
    }

    /// Current generation number.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Total provider attempts made by this router.
    pub fn attempts_total(&self) -> usize {
        self.attempts_total.load(Ordering::Relaxed)
    }

    /// Replace the provider set with a new generation; in-flight snapshots pin
    /// the old providers until they finish.
    pub fn replace_providers(&self, providers: Vec<Arc<dyn DecisionProvider>>) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self.providers.write().expect("router lock") = Arc::new(SnapshotInner {
            generation,
            providers,
        });
        generation
    }

    /// Pin the current provider set for one request.
    pub fn snapshot(&self) -> ProviderSnapshot {
        let inner = self.providers.read().expect("router lock").clone();
        ProviderSnapshot {
            generation: inner.generation,
            providers: inner.providers.clone(),
        }
    }

    /// Execute one request against the current provider generation.
    pub async fn execute(
        &self,
        request: &DecisionRequest,
        contract: &DecisionContract,
        cancel: &CancelToken,
    ) -> Result<RoutedResult, DecisionError> {
        let snapshot = self.snapshot();
        self.execute_with_snapshot(&snapshot, request, contract, cancel)
            .await
    }

    /// Execute one request against a previously pinned snapshot.
    pub async fn execute_with_snapshot(
        &self,
        snapshot: &ProviderSnapshot,
        request: &DecisionRequest,
        contract: &DecisionContract,
        cancel: &CancelToken,
    ) -> Result<RoutedResult, DecisionError> {
        let deadline_ms = request
            .deadline_ms
            .unwrap_or(self.config.default_deadline_ms);
        let deadline_ms = request
            .budget
            .max_latency_ms
            .map_or(deadline_ms, |limit| deadline_ms.min(limit));
        let deadline = Instant::now() + Duration::from_millis(deadline_ms);
        let mut eligible: Vec<Arc<dyn DecisionProvider>> = snapshot
            .providers
            .iter()
            .filter(|provider| {
                provider.health() != ProviderHealth::Unhealthy
                    && provider.capabilities().supports(request, contract)
                    && contract
                        .policy
                        .allowed_providers
                        .as_ref()
                        .is_none_or(|allowed| allowed.iter().any(|id| id == provider.id()))
                    && request
                        .budget
                        .max_cost_micros
                        .is_none_or(|max| provider.capabilities().estimated_cost_micros <= max)
            })
            .cloned()
            .collect();
        eligible.sort_by_key(|provider| {
            let caps = provider.capabilities();
            (
                caps.estimated_cost_micros,
                caps.estimated_latency_ms,
                provider.id().to_string(),
            )
        });
        let limit = if self.config.max_attempts == 0 {
            eligible.len()
        } else {
            self.config.max_attempts.min(eligible.len())
        };
        if eligible.is_empty() {
            return Err(DecisionError::Provider {
                provider: "router".into(),
                reason: "no provider satisfies capabilities, classification, health and budget"
                    .into(),
            });
        }
        let mut last_error = None;
        for provider in eligible.into_iter().take(limit) {
            if cancel.is_cancelled() {
                return Err(DecisionError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(DecisionError::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);
            self.attempts_total.fetch_add(1, Ordering::Relaxed);
            let outcome =
                tokio::time::timeout(remaining, provider.decide(request, contract, cancel)).await;
            match outcome {
                Ok(Ok(result)) => {
                    let usage = &result.usage;
                    if request
                        .budget
                        .max_cost_micros
                        .is_some_and(|max| usage.cost_micros > max)
                    {
                        last_error = Some(DecisionError::BudgetExceeded);
                        continue;
                    }
                    if request.budget.max_tokens.is_some_and(|max| {
                        usage.input_tokens.saturating_add(usage.output_tokens) > max
                    }) {
                        last_error = Some(DecisionError::BudgetExceeded);
                        continue;
                    }
                    return Ok(RoutedResult {
                        result,
                        generation: snapshot.generation,
                        attempts: 1,
                    });
                }
                Ok(Err(error)) => {
                    let mapped = map_provider_error(provider.id(), error);
                    if matches!(mapped, DecisionError::Cancelled) {
                        return Err(mapped);
                    }
                    last_error = Some(mapped);
                }
                Err(_) => {
                    last_error = Some(DecisionError::Timeout);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| DecisionError::Provider {
            provider: "router".into(),
            reason: "no provider attempted".into(),
        }))
    }
}

fn map_provider_error(provider: &str, error: ProviderError) -> DecisionError {
    match error {
        ProviderError::Timeout => DecisionError::Timeout,
        ProviderError::Cancelled => DecisionError::Cancelled,
        ProviderError::BudgetExceeded(reason) => {
            let _ = reason;
            DecisionError::BudgetExceeded
        }
        ProviderError::Malformed(reason) | ProviderError::Protocol(reason) => {
            DecisionError::InvalidResult(format!("{provider}: {reason}"))
        }
        ProviderError::Unavailable(reason) | ProviderError::Internal(reason) => {
            DecisionError::Provider {
                provider: provider.to_string(),
                reason,
            }
        }
    }
}

/// Deterministic rules provider: never invents candidates or probabilities.
#[derive(Debug, Clone)]
pub struct DeterministicProvider {
    id: String,
    model_id: String,
    model_version: String,
    preference: Vec<String>,
    capabilities: ProviderCapabilities,
}

impl DeterministicProvider {
    /// Create a deterministic provider with no preference order.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            model_id: "deterministic-rules".into(),
            model_version: "1".into(),
            preference: Vec::new(),
            capabilities: ProviderCapabilities {
                decision_types: vec![
                    DecisionType::Choice,
                    DecisionType::Score,
                    DecisionType::Binary,
                ],
                max_candidates: 256,
                supports_probabilities: true,
                supports_rank_only: true,
                max_data_classification: DataClassification::Secret,
                estimated_latency_ms: 1,
                estimated_cost_micros: 0,
                extra_capabilities: vec!["deterministic".into(), "local".into()],
            },
        }
    }

    /// Prefer candidates by this explicit order; unlisted candidates keep
    /// their request order after listed ones.
    pub fn with_preference(mut self, preference: Vec<String>) -> Self {
        self.preference = preference;
        self
    }

    /// Override advertised capabilities.
    pub fn with_capabilities(mut self, capabilities: ProviderCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }
}

fn finite(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
}

#[async_trait]
impl DecisionProvider for DeterministicProvider {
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
        match request.decision_type {
            DecisionType::Choice => {
                let probabilities: Option<Vec<ProbabilityEntry>> = request
                    .candidates
                    .iter()
                    .map(|candidate| {
                        finite(candidate.attributes.get("deterministic_probability")).map(
                            |probability| ProbabilityEntry {
                                candidate_id: candidate.id.clone(),
                                probability,
                            },
                        )
                    })
                    .collect();
                let probabilities = match contract.score_semantics {
                    ScoreSemantics::Probability => {
                        let Some(entries) = probabilities else {
                            return Ok(ProviderResult::abstain(
                                &self.id,
                                &self.model_id,
                                &self.model_version,
                                ProviderOutput::Choice(ChoiceOutput::default()),
                                "no deterministic probability attributes",
                            ));
                        };
                        Some(entries)
                    }
                    _ => None,
                };
                let scores: Option<Vec<CandidateScore>> = request
                    .candidates
                    .iter()
                    .map(|candidate| {
                        finite(candidate.attributes.get("deterministic_score"))
                            .map(|score| CandidateScore::scored(candidate.id.clone(), score))
                    })
                    .collect();
                if let Some(mut scored) = scores {
                    scored.sort_by(|left, right| {
                        right
                            .score
                            .unwrap_or_default()
                            .total_cmp(&left.score.unwrap_or_default())
                            .then_with(|| left.candidate_id.cmp(&right.candidate_id))
                    });
                    if contract.score_semantics == ScoreSemantics::RankOnly {
                        for score in &mut scored {
                            score.score = None;
                        }
                    }
                    for (index, score) in scored.iter_mut().enumerate() {
                        score.rank = Some(index as u32 + 1);
                    }
                    return Ok(ProviderResult::choice(
                        &self.id,
                        &self.model_id,
                        &self.model_version,
                        ChoiceOutput {
                            ranked: scored,
                            probabilities,
                        },
                    ));
                }
                if let Some(probabilities) = probabilities {
                    let mut ordered_probs = probabilities.clone();
                    ordered_probs.sort_by(|left, right| {
                        right
                            .probability
                            .total_cmp(&left.probability)
                            .then_with(|| left.candidate_id.cmp(&right.candidate_id))
                    });
                    let ranked = ordered_probs
                        .iter()
                        .enumerate()
                        .map(|(index, entry)| CandidateScore {
                            candidate_id: entry.candidate_id.clone(),
                            score: None,
                            rank: Some(index as u32 + 1),
                            explanation: None,
                        })
                        .collect();
                    return Ok(ProviderResult::choice(
                        &self.id,
                        &self.model_id,
                        &self.model_version,
                        ChoiceOutput {
                            ranked,
                            probabilities: Some(probabilities),
                        },
                    ));
                }
                if self.preference.is_empty() {
                    return Ok(ProviderResult::abstain(
                        &self.id,
                        &self.model_id,
                        &self.model_version,
                        ProviderOutput::Choice(ChoiceOutput::default()),
                        "no deterministic preference or score attributes",
                    ));
                }
                let mut ordered: Vec<&str> = self
                    .preference
                    .iter()
                    .filter(|preferred| {
                        request
                            .candidates
                            .iter()
                            .any(|candidate| candidate.id.as_str() == preferred.as_str())
                    })
                    .map(String::as_str)
                    .collect();
                for candidate in &request.candidates {
                    if !ordered.contains(&candidate.id.as_str()) {
                        ordered.push(candidate.id.as_str());
                    }
                }
                let ranked: Vec<CandidateScore> = ordered
                    .into_iter()
                    .enumerate()
                    .map(|(index, id)| CandidateScore {
                        candidate_id: id.to_string(),
                        score: None,
                        rank: Some(index as u32 + 1),
                        explanation: None,
                    })
                    .collect();
                if matches!(contract.score_semantics, ScoreSemantics::Probability) {
                    return Ok(ProviderResult::abstain(
                        &self.id,
                        &self.model_id,
                        &self.model_version,
                        ProviderOutput::Choice(ChoiceOutput {
                            ranked,
                            probabilities: None,
                        }),
                        "preference ranking carries no probability semantics",
                    ));
                }
                Ok(ProviderResult::choice(
                    &self.id,
                    &self.model_id,
                    &self.model_version,
                    ChoiceOutput {
                        ranked,
                        probabilities: None,
                    },
                ))
            }
            DecisionType::Score => {
                let Some(scored) = request
                    .candidates
                    .iter()
                    .map(|candidate| {
                        finite(candidate.attributes.get("deterministic_score")).map(|score| {
                            CandidateScore {
                                candidate_id: candidate.id.clone(),
                                score: Some(score),
                                rank: None,
                                explanation: None,
                            }
                        })
                    })
                    .collect::<Option<Vec<_>>>()
                else {
                    return Ok(ProviderResult::abstain(
                        &self.id,
                        &self.model_id,
                        &self.model_version,
                        ProviderOutput::Score(ScoreOutput::default()),
                        "missing deterministic_score attributes",
                    ));
                };
                Ok(ProviderResult::score(
                    &self.id,
                    &self.model_id,
                    &self.model_version,
                    ScoreOutput { scored },
                ))
            }
            DecisionType::Binary => {
                let label = request
                    .candidates
                    .first()
                    .and_then(|candidate| candidate.attributes.get("deterministic_label"))
                    .and_then(Value::as_bool);
                let score = request
                    .candidates
                    .first()
                    .and_then(|candidate| finite(candidate.attributes.get("deterministic_score")));
                let Some(label) = label else {
                    return Ok(ProviderResult::abstain(
                        &self.id,
                        &self.model_id,
                        &self.model_version,
                        ProviderOutput::Binary(BinaryOutput::default()),
                        "missing deterministic_label attribute",
                    ));
                };
                Ok(ProviderResult::binary(
                    &self.id,
                    &self.model_id,
                    &self.model_version,
                    BinaryOutput {
                        label: Some(label),
                        score,
                    },
                ))
            }
        }
    }
}

/// Scripted behaviour for a mock provider.
#[derive(Debug, Clone)]
pub enum MockBehavior {
    /// Return the given result.
    Respond(Box<ProviderResult>),
    /// Return a malformed-output error.
    Malformed(String),
    /// Return an unavailable error.
    Unavailable(String),
    /// Sleep for the given duration before answering.
    Sleep(Duration, Box<ProviderResult>),
}

/// Scripted provider for tests and conformance checks.
pub struct MockProvider {
    id: String,
    model_id: String,
    model_version: String,
    capabilities: ProviderCapabilities,
    health: Mutex<ProviderHealth>,
    behaviors: Mutex<Vec<MockBehavior>>,
    calls: AtomicUsize,
    last: Mutex<Option<MockBehavior>>,
}

impl MockProvider {
    /// Create a mock provider with a healthy default capability set.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            model_id: "mock-model".into(),
            model_version: "1".into(),
            capabilities: ProviderCapabilities {
                decision_types: vec![
                    DecisionType::Choice,
                    DecisionType::Score,
                    DecisionType::Binary,
                ],
                supports_probabilities: true,
                supports_rank_only: true,
                max_data_classification: DataClassification::Confidential,
                ..ProviderCapabilities::default()
            },
            health: Mutex::new(ProviderHealth::Healthy),
            behaviors: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            last: Mutex::new(None),
        }
    }

    /// Set model identity fields.
    pub fn with_model(
        mut self,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
    ) -> Self {
        self.model_id = model_id.into();
        self.model_version = model_version.into();
        self
    }

    /// Set capabilities.
    pub fn with_capabilities(mut self, capabilities: ProviderCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Queue behaviours; when exhausted the last one repeats.
    pub fn with_behaviors(self, behaviors: Vec<MockBehavior>) -> Self {
        *self.behaviors.lock().expect("behaviors lock") = behaviors;
        self
    }

    /// Set health status.
    pub fn set_health(&self, health: ProviderHealth) {
        *self.health.lock().expect("health lock") = health;
    }

    /// Number of calls received.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn next_behavior(&self) -> Option<MockBehavior> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut behaviors = self.behaviors.lock().expect("behaviors lock");
        if behaviors.is_empty() {
            return None;
        }
        let behavior = if behaviors.len() > 1 {
            behaviors.remove(0)
        } else {
            behaviors[0].clone()
        };
        *self.last.lock().expect("last lock") = Some(behavior.clone());
        Some(behavior)
    }
}

#[async_trait]
impl DecisionProvider for MockProvider {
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

    fn health(&self) -> ProviderHealth {
        *self.health.lock().expect("health lock")
    }

    async fn decide(
        &self,
        _request: &DecisionRequest,
        _contract: &DecisionContract,
        cancel: &CancelToken,
    ) -> Result<ProviderResult, ProviderError> {
        let behavior = self.next_behavior();
        match behavior {
            None => Ok(ProviderResult {
                protocol_version: CURRENT_PROTOCOL_VERSION,
                provider_id: self.id.clone(),
                model_id: self.model_id.clone(),
                model_version: self.model_version.clone(),
                output: ProviderOutput::Choice(ChoiceOutput::default()),
                claimed_confidence: None,
                usage: ProviderUsage::default(),
                abstained: true,
                abstain_reason: Some("mock has no scripted behavior".into()),
            }),
            Some(MockBehavior::Respond(result)) => Ok(*result),
            Some(MockBehavior::Malformed(message)) => Err(ProviderError::Malformed(message)),
            Some(MockBehavior::Unavailable(message)) => Err(ProviderError::Unavailable(message)),
            Some(MockBehavior::Sleep(duration, result)) => {
                tokio::time::sleep(duration).await;
                cancel.check()?;
                Ok(*result)
            }
        }
    }
}

/// Helper to build a mock choice result.
pub fn mock_choice_result(
    provider_id: &str,
    contract: &DecisionContract,
    request: &DecisionRequest,
    probabilities: &[(&str, f64)],
) -> ProviderResult {
    let _ = request;
    let ranked: Vec<CandidateScore> = probabilities
        .iter()
        .enumerate()
        .map(|(index, (candidate_id, _))| CandidateScore {
            candidate_id: (*candidate_id).to_string(),
            score: None,
            rank: Some(index as u32 + 1),
            explanation: None,
        })
        .collect();
    let explicit = matches!(contract.score_semantics, ScoreSemantics::Probability).then(|| {
        probabilities
            .iter()
            .map(|(candidate_id, probability)| ProbabilityEntry {
                candidate_id: (*candidate_id).to_string(),
                probability: *probability,
            })
            .collect()
    });
    let claimed = probabilities
        .iter()
        .map(|(_, probability)| *probability)
        .fold(None, |acc: Option<f64>, p| {
            Some(acc.map_or(p, |a| a.max(p)))
        });
    let mut result = ProviderResult::choice(
        provider_id,
        "mock-model",
        "1",
        ChoiceOutput {
            ranked,
            probabilities: explicit,
        },
    );
    result.claimed_confidence = claimed;
    result
}

/// Candidate ids referenced by a result, for debugging and tests.
pub fn result_candidate_ids(result: &ProviderResult) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    match &result.output {
        ProviderOutput::Choice(output) => {
            ids.extend(output.ranked.iter().map(|item| item.candidate_id.clone()));
            if let Some(probabilities) = &output.probabilities {
                ids.extend(probabilities.iter().map(|entry| entry.candidate_id.clone()));
            }
        }
        ProviderOutput::Score(output) => {
            ids.extend(output.scored.iter().map(|item| item.candidate_id.clone()));
        }
        ProviderOutput::Binary(_) => {}
    }
    ids
}
