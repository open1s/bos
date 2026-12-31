//! Offline benchmark runner, dataset format and strategy comparison.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::calibration::{CalibrationSample, compute_calibration};
use super::evaluator::AdoptionMode;
use super::orchestrator::{DecisionEngine, DecisionRun};
use super::types::{ContractRef, DecisionError, DecisionOutcome, Recommendation};

/// Ground-truth label for one benchmark case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Label {
    /// Correct candidate id.
    Choice(String),
    /// Correct binary answer (`true` = positive).
    Binary(bool),
    /// Correct ordinal score.
    Score(f64),
}

/// One fixed benchmark case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkCase {
    /// Stable case id.
    pub id: String,
    /// Task description shown to strategies.
    pub task: String,
    /// Ground-truth label.
    pub label: Label,
    /// Decision request supplied to the decision engine.
    pub request: super::types::DecisionRequest,
}

/// Model/provider identity recorded with a benchmark report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkIdentity {
    /// Dataset name.
    pub dataset: String,
    /// Dataset version.
    pub version: String,
    /// Contract reference.
    pub contract: ContractRef,
    /// Provider id(s) under test.
    pub provider_id: String,
    /// Model id(s) under test.
    pub model_id: String,
    /// Model version(s) under test.
    pub model_version: String,
    /// Seed for any randomized strategy; deterministic runners ignore it.
    pub seed: u64,
}

/// One strategy's result for one case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkCaseResult {
    /// Predicted decision, when the strategy produced one.
    pub prediction: Option<Label>,
    /// Confidence attached to the prediction, when available.
    pub confidence: Option<f64>,
    /// Whether the task succeeded end to end.
    pub task_success: bool,
    /// Whether the strategy adopted the prediction without fallback.
    pub accepted: bool,
    /// Whether the strategy abstained.
    pub abstained: bool,
    /// Billed tokens.
    pub tokens: u32,
    /// Billed cost in micro-currency units.
    pub cost_micros: u64,
    /// End-to-end latency.
    pub latency_ms: u64,
    /// Error message, when the strategy failed.
    pub error: Option<String>,
}

impl BenchmarkCaseResult {
    /// Build a result from a decision run.
    pub fn from_run(run: &DecisionRun, tokens: u32, cost_micros: u64, latency_ms: u64) -> Self {
        let (prediction, confidence) = match (&run.outcome, &run.recommendation) {
            (DecisionOutcome::Recommended, Some(recommendation)) => match recommendation {
                Recommendation::Choice {
                    candidate_id,
                    confidence,
                    ..
                } => (Some(Label::Choice(candidate_id.clone())), *confidence),
                Recommendation::Binary {
                    positive,
                    confidence,
                } => (Some(Label::Binary(*positive)), *confidence),
                Recommendation::Score { scores } => {
                    (scores.first().map(|(_, score)| Label::Score(*score)), None)
                }
            },
            _ => (None, None),
        };
        Self {
            prediction,
            confidence,
            task_success: false,
            accepted: matches!(
                run.disposition,
                super::types::PolicyDisposition::AutoAdopted
            ),
            abstained: matches!(
                run.outcome,
                DecisionOutcome::Abstained
                    | DecisionOutcome::Unavailable
                    | DecisionOutcome::InvalidResult
            ),
            tokens,
            cost_micros,
            latency_ms,
            error: None,
        }
    }
}

/// A strategy under test.
#[async_trait]
pub trait BenchmarkStrategy: Send + Sync {
    /// Strategy name shown in reports.
    fn name(&self) -> &str;
    /// Run one case.
    async fn run_case(&self, case: &BenchmarkCase) -> BenchmarkCaseResult;
}

/// Decision-only strategy: adopts recommendations when the adoption mode and
/// contract allow it; otherwise falls back to the case's ground truth via the
/// runtime acceptance hook supplied by the caller.
pub struct DecisionOnlyStrategy {
    name: String,
    engine: Arc<dyn DecisionEngine>,
    mode: AdoptionMode,
    acceptance: Arc<dyn TaskAcceptance>,
}

impl DecisionOnlyStrategy {
    /// Create a decision-only strategy.
    pub fn new(
        name: impl Into<String>,
        engine: Arc<dyn DecisionEngine>,
        mode: AdoptionMode,
        acceptance: Arc<dyn TaskAcceptance>,
    ) -> Self {
        Self {
            name: name.into(),
            engine,
            mode,
            acceptance,
        }
    }
}

/// Runtime acceptance oracle used to score task success (deterministic in
/// production, ground-truth labelling in offline benchmarks).
pub trait TaskAcceptance: Send + Sync {
    /// Whether executing this recommendation completes the case successfully.
    fn accepts(&self, case: &BenchmarkCase, prediction: &Label) -> bool;
}

/// Ground-truth acceptance for offline datasets.
pub struct GroundTruthAcceptance;

impl TaskAcceptance for GroundTruthAcceptance {
    fn accepts(&self, case: &BenchmarkCase, prediction: &Label) -> bool {
        prediction_matches(case, prediction)
    }
}

/// Whether a prediction matches the case label.
pub fn prediction_matches(case: &BenchmarkCase, prediction: &Label) -> bool {
    match (&case.label, prediction) {
        (Label::Choice(left), Label::Choice(right)) => left == right,
        (Label::Binary(left), Label::Binary(right)) => left == right,
        (Label::Score(left), Label::Score(right)) => (left - right).abs() <= 0.5,
        _ => false,
    }
}

#[async_trait]
impl BenchmarkStrategy for DecisionOnlyStrategy {
    fn name(&self) -> &str {
        &self.name
    }

    async fn run_case(&self, case: &BenchmarkCase) -> BenchmarkCaseResult {
        let started = std::time::Instant::now();
        let run = self.engine.decide(case.request.clone(), self.mode).await;
        let usage = run
            .result
            .as_ref()
            .map(|result| result.usage.clone())
            .unwrap_or_default();
        let mut result = BenchmarkCaseResult::from_run(
            &run,
            usage.input_tokens.saturating_add(usage.output_tokens),
            usage.cost_micros,
            if usage.latency_ms > 0 {
                usage.latency_ms
            } else {
                started.elapsed().as_millis() as u64
            },
        );
        if let Some(prediction) = &result.prediction {
            result.task_success = result.accepted && self.acceptance.accepts(case, prediction);
        }
        result
    }
}

/// LLM-only baseline runner supplied by the host (the existing LLM path).
pub trait LlmBaseline: Send + Sync {
    /// Run the existing LLM-only path for one case.
    fn run_case(
        &self,
        case: &BenchmarkCase,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BenchmarkCaseResult> + Send + '_>>;
}

/// LLM-only baseline strategy.
pub struct LlmOnlyStrategy {
    name: String,
    baseline: Arc<dyn LlmBaseline>,
}

impl LlmOnlyStrategy {
    /// Wrap a host LLM baseline.
    pub fn new(name: impl Into<String>, baseline: Arc<dyn LlmBaseline>) -> Self {
        Self {
            name: name.into(),
            baseline,
        }
    }
}

#[async_trait]
impl BenchmarkStrategy for LlmOnlyStrategy {
    fn name(&self) -> &str {
        &self.name
    }

    async fn run_case(&self, case: &BenchmarkCase) -> BenchmarkCaseResult {
        self.baseline.run_case(case).await
    }
}

/// Hybrid strategy: adopt a flag-flagged decision recommendation when the
/// contract allows it; otherwise run the LLM baseline path.
pub struct HybridStrategy {
    name: String,
    engine: Arc<dyn DecisionEngine>,
    acceptance: Arc<dyn TaskAcceptance>,
    baseline: Arc<dyn LlmBaseline>,
}

impl HybridStrategy {
    /// Create a hybrid strategy.
    pub fn new(
        name: impl Into<String>,
        engine: Arc<dyn DecisionEngine>,
        acceptance: Arc<dyn TaskAcceptance>,
        baseline: Arc<dyn LlmBaseline>,
    ) -> Self {
        Self {
            name: name.into(),
            engine,
            acceptance,
            baseline,
        }
    }
}

#[async_trait]
impl BenchmarkStrategy for HybridStrategy {
    fn name(&self) -> &str {
        &self.name
    }

    async fn run_case(&self, case: &BenchmarkCase) -> BenchmarkCaseResult {
        let started = std::time::Instant::now();
        let run = self
            .engine
            .decide(case.request.clone(), AdoptionMode::Flagged)
            .await;
        let decision_accepted = matches!(
            run.disposition,
            super::types::PolicyDisposition::AutoAdopted
        ) && run.recommendation.is_some();
        if decision_accepted {
            let usage = run
                .result
                .as_ref()
                .map(|result| result.usage.clone())
                .unwrap_or_default();
            let mut result = BenchmarkCaseResult::from_run(
                &run,
                usage.input_tokens.saturating_add(usage.output_tokens),
                usage.cost_micros,
                if usage.latency_ms > 0 {
                    usage.latency_ms
                } else {
                    started.elapsed().as_millis() as u64
                },
            );
            if let Some(prediction) = &result.prediction {
                result.task_success = self.acceptance.accepts(case, prediction);
            }
            return result;
        }
        let decision_tokens: u32 = run
            .result
            .as_ref()
            .map(|result| {
                result
                    .usage
                    .input_tokens
                    .saturating_add(result.usage.output_tokens)
            })
            .unwrap_or(0);
        let decision_cost: u64 = run
            .result
            .as_ref()
            .map(|result| result.usage.cost_micros)
            .unwrap_or(0);
        let mut fallback = self.baseline.run_case(case).await;
        fallback.tokens = fallback.tokens.saturating_add(decision_tokens);
        fallback.cost_micros = fallback.cost_micros.saturating_add(decision_cost);
        fallback
    }
}

/// Aggregated metrics for one strategy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkReport {
    /// Strategy name.
    pub strategy: String,
    /// Number of cases.
    pub case_count: usize,
    /// Fraction of cases whose prediction matched the label.
    pub decision_accuracy: f64,
    /// Fraction of cases that succeeded end to end.
    pub task_success_rate: f64,
    /// Fraction of accepted decisions that were wrong (0 when none accepted).
    pub false_acceptance_rate: f64,
    /// Fraction of cases where the strategy abstained or was unavailable.
    pub abstention_rate: f64,
    /// Expected calibration error over confidence-bearing predictions.
    pub ece: Option<f64>,
    /// Brier score over confidence-bearing predictions.
    pub brier: Option<f64>,
    /// Median latency in milliseconds.
    pub latency_p50_ms: u64,
    /// 95th percentile latency in milliseconds.
    pub latency_p95_ms: u64,
    /// Total billed tokens.
    pub total_tokens: u64,
    /// Total billed cost in micro-currency units.
    pub total_cost_micros: u64,
    /// Cost per task in micro-currency units.
    pub cost_per_task_micros: f64,
    /// Per-case results, in input order.
    pub cases: Vec<BenchmarkCaseResult>,
}

fn percentile(sorted: &[u64], fraction: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() as f64 * fraction).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[index]
}

/// Aggregate per-case results into a report.
pub fn aggregate_report(
    strategy: &str,
    cases: &[BenchmarkCase],
    results: &[BenchmarkCaseResult],
) -> Result<BenchmarkReport, DecisionError> {
    if cases.len() != results.len() {
        return Err(DecisionError::Evaluation(
            "case/result count mismatch".into(),
        ));
    }
    let count = cases.len();
    if count == 0 {
        return Err(DecisionError::Evaluation("benchmark has no cases".into()));
    }
    let mut correct_predictions = 0usize;
    let mut task_success = 0usize;
    let mut accepted = 0usize;
    let mut accepted_wrong = 0usize;
    let mut abstained = 0usize;
    let mut total_tokens = 0u64;
    let mut total_cost = 0u64;
    let mut latencies = Vec::with_capacity(count);
    let mut calibration_samples = Vec::new();
    for (case, result) in cases.iter().zip(results.iter()) {
        if let Some(prediction) = &result.prediction {
            let matches = prediction_matches(case, prediction);
            if matches {
                correct_predictions += 1;
            }
            if result.accepted {
                accepted += 1;
                if !matches {
                    accepted_wrong += 1;
                }
            }
            if let Some(confidence) = result.confidence {
                calibration_samples.push(CalibrationSample {
                    confidence: confidence.clamp(0.0, 1.0),
                    correct: matches,
                });
            }
        }
        if result.task_success {
            task_success += 1;
        }
        if result.abstained {
            abstained += 1;
        }
        total_tokens += result.tokens as u64;
        total_cost += result.cost_micros;
        latencies.push(result.latency_ms);
    }
    latencies.sort_unstable();
    let (ece, brier) = if calibration_samples.is_empty() {
        (None, None)
    } else {
        let metrics = compute_calibration(&calibration_samples, 10)?;
        (Some(metrics.ece), Some(metrics.brier))
    };
    Ok(BenchmarkReport {
        strategy: strategy.to_string(),
        case_count: count,
        decision_accuracy: correct_predictions as f64 / count as f64,
        task_success_rate: task_success as f64 / count as f64,
        false_acceptance_rate: if accepted == 0 {
            0.0
        } else {
            accepted_wrong as f64 / accepted as f64
        },
        abstention_rate: abstained as f64 / count as f64,
        ece,
        brier,
        latency_p50_ms: percentile(&latencies, 0.5),
        latency_p95_ms: percentile(&latencies, 0.95),
        total_tokens,
        total_cost_micros: total_cost,
        cost_per_task_micros: total_cost as f64 / count as f64,
        cases: results.to_vec(),
    })
}

/// Run every strategy over every case.
pub async fn run_benchmark(
    strategies: &[Arc<dyn BenchmarkStrategy>],
    cases: &[BenchmarkCase],
) -> Result<Vec<BenchmarkReport>, DecisionError> {
    let mut reports = Vec::with_capacity(strategies.len());
    for strategy in strategies {
        let mut results = Vec::with_capacity(cases.len());
        for case in cases {
            results.push(strategy.run_case(case).await);
        }
        reports.push(aggregate_report(strategy.name(), cases, &results)?);
    }
    Ok(reports)
}

/// Non-inferiority comparison of a candidate report against a baseline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NonInferiority {
    /// Candidate strategy name.
    pub candidate: String,
    /// Baseline strategy name.
    pub baseline: String,
    /// Whether task success is not worse than the baseline within margin.
    pub task_success_noninferior: bool,
    /// Whether cost, latency or false acceptance measurably improved.
    pub has_measurable_benefit: bool,
    /// Whether automatic adoption may be widened for this candidate.
    pub adoption_allowed: bool,
    /// Difference in task success rate (`candidate - baseline`).
    pub task_success_delta: f64,
}

/// Compare candidate against baseline with a non-inferiority margin.
pub fn compare_noninferiority(
    candidate: &BenchmarkReport,
    baseline: &BenchmarkReport,
    success_margin: f64,
) -> NonInferiority {
    let delta = candidate.task_success_rate - baseline.task_success_rate;
    let task_success_noninferior = delta >= -success_margin;
    let cost_better = candidate.cost_per_task_micros < baseline.cost_per_task_micros;
    let latency_better = candidate.latency_p95_ms < baseline.latency_p95_ms;
    let error_better = candidate.false_acceptance_rate < baseline.false_acceptance_rate;
    let has_measurable_benefit = cost_better || latency_better || error_better;
    NonInferiority {
        candidate: candidate.strategy.clone(),
        baseline: baseline.strategy.clone(),
        task_success_noninferior,
        has_measurable_benefit,
        adoption_allowed: task_success_noninferior && has_measurable_benefit,
        task_success_delta: delta,
    }
}

/// Parse a JSONL benchmark dataset (one [`BenchmarkCase`] JSON object per line).
pub fn load_cases_jsonl(text: &str) -> Result<Vec<BenchmarkCase>, DecisionError> {
    let mut cases = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let case: BenchmarkCase = serde_json::from_str(line)
            .map_err(|error| DecisionError::Evaluation(format!("line {}: {error}", index + 1)))?;
        cases.push(case);
    }
    if cases.is_empty() {
        return Err(DecisionError::Evaluation("dataset is empty".into()));
    }
    Ok(cases)
}

/// Serialize cases as JSONL.
pub fn dump_cases_jsonl(cases: &[BenchmarkCase]) -> Result<String, DecisionError> {
    let mut text = String::new();
    for case in cases {
        let line = serde_json::to_string(case)
            .map_err(|error| DecisionError::Evaluation(error.to_string()))?;
        text.push_str(&line);
        text.push('\n');
    }
    Ok(text)
}
