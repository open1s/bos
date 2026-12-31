//! Raw output validation, calibration lookup and abstention/escalation policy.

use std::collections::BTreeSet;

use super::calibration::{CalibrationLookup, CalibrationTable, ThresholdLookup, ThresholdTable};
use super::contract::{DecisionContract, ScoreSemantics};
use super::types::{
    CURRENT_PROTOCOL_VERSION, CalibrationStatus, CandidateScore, DecisionEvaluation,
    DecisionOutcome, DecisionRequest, DecisionType, FallbackAction, PolicyDisposition,
    ProviderOutput, ProviderResult, ReasonCode, Recommendation,
};

/// Result of evaluating one provider result.
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluationResult {
    /// Policy evaluation record.
    pub evaluation: DecisionEvaluation,
    /// Recommendation, present only for [`DecisionOutcome::Recommended`].
    pub recommendation: Option<Recommendation>,
}

/// Deduplicated reason-code collector.
#[derive(Debug, Default)]
struct Reasons(Vec<ReasonCode>);

impl Reasons {
    fn push(&mut self, code: ReasonCode) {
        if !self.0.contains(&code) {
            self.0.push(code);
        }
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn into_vec(self) -> Vec<ReasonCode> {
        self.0
    }
}

/// Evaluates provider results and owns calibration/threshold tables.
#[derive(Debug, Clone, Default)]
pub struct DecisionEvaluator {
    calibration: CalibrationTable,
    thresholds: ThresholdTable,
}

impl DecisionEvaluator {
    /// Empty evaluator with no calibration or threshold profiles.
    pub fn new() -> Self {
        Self::default()
    }

    /// Access the calibration table.
    pub fn calibration(&self) -> &CalibrationTable {
        &self.calibration
    }

    /// Mutably access the calibration table.
    pub fn calibration_mut(&mut self) -> &mut CalibrationTable {
        &mut self.calibration
    }

    /// Access the threshold table.
    pub fn thresholds(&self) -> &ThresholdTable {
        &self.thresholds
    }

    /// Mutably access the threshold table.
    pub fn thresholds_mut(&mut self) -> &mut ThresholdTable {
        &mut self.thresholds
    }

    /// Evaluate a raw provider result at `now_ms`.
    pub fn evaluate(
        &self,
        request: &DecisionRequest,
        contract: &DecisionContract,
        result: &ProviderResult,
        now_ms: u64,
    ) -> EvaluationResult {
        let mut reasons = Reasons::default();

        if result.protocol_version != CURRENT_PROTOCOL_VERSION {
            reasons.push(ReasonCode::ProtocolMismatch);
            return invalid(reasons.into_vec());
        }
        if result.abstained {
            reasons.push(ReasonCode::AbstainedByProvider);
            return EvaluationResult {
                evaluation: DecisionEvaluation {
                    schema_valid: true,
                    calibration: CalibrationStatus::Uncalibrated,
                    threshold_profile: None,
                    reason_codes: reasons.into_vec(),
                    calibrated_confidence: None,
                    outcome: DecisionOutcome::Abstained,
                },
                recommendation: None,
            };
        }
        let output_matches = matches!(
            (&result.output, request.decision_type),
            (ProviderOutput::Choice(_), DecisionType::Choice)
                | (ProviderOutput::Score(_), DecisionType::Score)
                | (ProviderOutput::Binary(_), DecisionType::Binary)
        );
        if !output_matches {
            reasons.push(ReasonCode::TypeMismatch);
        }
        if let Some(confidence) = result.claimed_confidence {
            if !confidence.is_finite() {
                reasons.push(ReasonCode::NonFiniteValue);
            } else if !(0.0..=1.0).contains(&confidence) {
                reasons.push(ReasonCode::OutOfRange);
            }
        }
        if !reasons.is_empty() {
            return invalid(reasons.into_vec());
        }

        let validated = match validate_output(request, contract, result, &mut reasons) {
            Some(validated) if reasons.is_empty() => validated,
            _ => return invalid(reasons.into_vec()),
        };

        let calibration_lookup = self.calibration.lookup(
            &request.contract,
            &result.provider_id,
            &result.model_id,
            &result.model_version,
            contract.policy.min_evidence_samples,
            now_ms,
        );
        let (calibration_status, calibrated_confidence) = match calibration_lookup {
            CalibrationLookup::Calibrated(profile) => {
                let calibrated = validated.raw_confidence.map(|raw| profile.calibrate(raw));
                (
                    CalibrationStatus::Calibrated {
                        profile_id: profile.profile_id.clone(),
                        sample_count: profile.sample_count,
                        ece: profile.ece,
                    },
                    calibrated,
                )
            }
            CalibrationLookup::Uncalibrated => {
                reasons.push(ReasonCode::Uncalibrated);
                (CalibrationStatus::Uncalibrated, validated.raw_confidence)
            }
            CalibrationLookup::InsufficientData {
                sample_count,
                required,
            } => {
                reasons.push(ReasonCode::InsufficientCalibrationData);
                (
                    CalibrationStatus::InsufficientData {
                        sample_count,
                        required,
                    },
                    validated.raw_confidence,
                )
            }
            CalibrationLookup::Stale(profile_id) => {
                reasons.push(ReasonCode::DistributionShift);
                (
                    CalibrationStatus::Stale { profile_id },
                    validated.raw_confidence,
                )
            }
        };

        let threshold_lookup = self.thresholds.select(
            &request.contract,
            &result.provider_id,
            &result.model_id,
            &result.model_version,
            contract.policy.min_evidence_samples,
            now_ms,
        );
        let mut threshold_profile = None;
        let mut threshold = contract.policy.abstention.min_confidence;
        match threshold_lookup {
            ThresholdLookup::Valid(profile) => {
                threshold = Some(profile.min_confidence);
                threshold_profile = Some(profile.id.clone());
            }
            ThresholdLookup::Stale(_) => {
                reasons.push(ReasonCode::DistributionShift);
            }
            ThresholdLookup::Missing => {}
        }

        let calibration_is_valid =
            matches!(calibration_status, CalibrationStatus::Calibrated { .. });
        let escalate = contract.policy.abstention.escalate_on_low_confidence;
        let mut evaluation = DecisionEvaluation {
            schema_valid: true,
            calibration: calibration_status,
            threshold_profile,
            reason_codes: reasons.into_vec(),
            calibrated_confidence,
            outcome: DecisionOutcome::Recommended,
        };

        if contract.policy.abstention.require_calibration && !calibration_is_valid {
            evaluation
                .reason_codes
                .push(ReasonCode::CalibrationRequired);
            evaluation.outcome = if escalate {
                evaluation.reason_codes.push(ReasonCode::EscalatedByPolicy);
                DecisionOutcome::Escalated
            } else {
                DecisionOutcome::Abstained
            };
            return EvaluationResult {
                evaluation,
                recommendation: None,
            };
        }

        if let Some(min_confidence) = threshold {
            match calibrated_confidence {
                Some(confidence) if confidence + 1e-12 >= min_confidence => {}
                Some(_) => {
                    evaluation.reason_codes.push(ReasonCode::LowConfidence);
                    evaluation.outcome = if escalate {
                        evaluation.reason_codes.push(ReasonCode::EscalatedByPolicy);
                        DecisionOutcome::Escalated
                    } else {
                        DecisionOutcome::Abstained
                    };
                    return EvaluationResult {
                        evaluation,
                        recommendation: None,
                    };
                }
                None => {
                    evaluation.reason_codes.push(ReasonCode::LowConfidence);
                    evaluation.outcome = if escalate {
                        evaluation.reason_codes.push(ReasonCode::EscalatedByPolicy);
                        DecisionOutcome::Escalated
                    } else {
                        DecisionOutcome::Abstained
                    };
                    return EvaluationResult {
                        evaluation,
                        recommendation: None,
                    };
                }
            }
        }

        let mut recommendation = validated.recommendation;
        if let Recommendation::Choice { confidence, .. } = &mut recommendation {
            *confidence = calibrated_confidence;
        }
        EvaluationResult {
            evaluation,
            recommendation: Some(recommendation),
        }
    }
}

fn invalid(reasons: Vec<ReasonCode>) -> EvaluationResult {
    EvaluationResult {
        evaluation: DecisionEvaluation {
            schema_valid: false,
            calibration: CalibrationStatus::Uncalibrated,
            threshold_profile: None,
            reason_codes: reasons,
            calibrated_confidence: None,
            outcome: DecisionOutcome::InvalidResult,
        },
        recommendation: None,
    }
}

struct Validated {
    recommendation: Recommendation,
    raw_confidence: Option<f64>,
}

fn validate_output(
    request: &DecisionRequest,
    contract: &DecisionContract,
    result: &ProviderResult,
    reasons: &mut Reasons,
) -> Option<Validated> {
    let known: BTreeSet<&str> = request
        .candidates
        .iter()
        .map(|candidate| candidate.id.as_str())
        .collect();
    let allow_partial = contract.policy.allow_partial;
    match &result.output {
        ProviderOutput::Choice(output) => {
            let mut seen_ranked = BTreeSet::new();
            for item in &output.ranked {
                if !known.contains(item.candidate_id.as_str()) {
                    reasons.push(ReasonCode::UnknownCandidate);
                }
                if !seen_ranked.insert(item.candidate_id.as_str()) {
                    reasons.push(ReasonCode::DuplicateCandidate);
                }
                if let Some(score) = item.score {
                    if !score.is_finite() {
                        reasons.push(ReasonCode::NonFiniteValue);
                    } else if let ScoreSemantics::BoundedScore { min, max } =
                        &contract.score_semantics
                        && (score < *min || score > *max)
                    {
                        reasons.push(ReasonCode::OutOfRange);
                    }
                }
                if item.rank == Some(0) {
                    reasons.push(ReasonCode::OutOfRange);
                }
            }
            let mut ranked_ids: Vec<String> = output
                .ranked
                .iter()
                .map(|item| item.candidate_id.clone())
                .collect();
            let mut probability_map: Option<Vec<(String, f64)>> = None;
            match &contract.score_semantics {
                ScoreSemantics::Probability => {
                    let Some(probabilities) = &output.probabilities else {
                        reasons.push(ReasonCode::InvalidOutput);
                        return None;
                    };
                    if probabilities.is_empty() {
                        reasons.push(ReasonCode::InvalidOutput);
                        return None;
                    }
                    let mut seen_probabilities = BTreeSet::new();
                    let mut sum = 0.0;
                    let mut pairs = Vec::new();
                    for entry in probabilities {
                        if !known.contains(entry.candidate_id.as_str()) {
                            reasons.push(ReasonCode::UnknownCandidate);
                        }
                        if !seen_probabilities.insert(entry.candidate_id.as_str()) {
                            reasons.push(ReasonCode::DuplicateCandidate);
                        }
                        if !entry.probability.is_finite() {
                            reasons.push(ReasonCode::NonFiniteValue);
                        } else if !(0.0..=1.0).contains(&entry.probability) {
                            reasons.push(ReasonCode::OutOfRange);
                        } else {
                            sum += entry.probability;
                        }
                        pairs.push((entry.candidate_id.clone(), entry.probability));
                    }
                    if (sum - 1.0).abs() > 0.01 {
                        reasons.push(ReasonCode::InvalidDistribution);
                    }
                    let missing: Vec<String> = request
                        .candidates
                        .iter()
                        .filter(|candidate| !seen_probabilities.contains(candidate.id.as_str()))
                        .map(|candidate| candidate.id.clone())
                        .collect();
                    if !missing.is_empty() && !allow_partial {
                        reasons.push(ReasonCode::MissingCandidate);
                    }
                    if ranked_ids.is_empty() {
                        pairs.sort_by(|left, right| {
                            right
                                .1
                                .total_cmp(&left.1)
                                .then_with(|| left.0.cmp(&right.0))
                        });
                        ranked_ids = pairs.iter().map(|(id, _)| id.clone()).collect();
                    }
                    for missing_id in missing {
                        if !ranked_ids.contains(&missing_id) {
                            ranked_ids.push(missing_id);
                        }
                    }
                    probability_map = Some(pairs);
                }
                ScoreSemantics::RankOnly | ScoreSemantics::BoundedScore { .. } => {
                    if output.probabilities.is_some() {
                        reasons.push(ReasonCode::InvalidOutput);
                    }
                    if ranked_ids.is_empty() {
                        reasons.push(ReasonCode::InvalidOutput);
                    }
                    if let ScoreSemantics::BoundedScore { min, max } = &contract.score_semantics {
                        for item in &output.ranked {
                            match item.score {
                                Some(score)
                                    if score.is_finite() && score >= *min && score <= *max => {}
                                Some(score) if !score.is_finite() => {
                                    reasons.push(ReasonCode::NonFiniteValue);
                                }
                                _ => reasons.push(ReasonCode::OutOfRange),
                            }
                        }
                    }
                    let missing: Vec<String> = request
                        .candidates
                        .iter()
                        .filter(|candidate| !seen_ranked.contains(candidate.id.as_str()))
                        .map(|candidate| candidate.id.clone())
                        .collect();
                    if !missing.is_empty() && !allow_partial {
                        reasons.push(ReasonCode::MissingCandidate);
                    }
                    for missing_id in missing {
                        ranked_ids.push(missing_id);
                    }
                }
                ScoreSemantics::BinaryProbability => {
                    reasons.push(ReasonCode::TypeMismatch);
                }
            }
            if ranked_ids.is_empty() {
                reasons.push(ReasonCode::InvalidOutput);
            }
            let raw_confidence = probability_map
                .as_ref()
                .map(|pairs| {
                    pairs
                        .iter()
                        .map(|(_, probability)| *probability)
                        .fold(f64::NEG_INFINITY, f64::max)
                })
                .filter(|_| output.probabilities.is_some())
                .or(result.claimed_confidence);
            let candidate_id = ranked_ids.first()?.clone();
            let confidence = raw_confidence.map(|value| value.clamp(0.0, 1.0));
            Some(Validated {
                recommendation: Recommendation::Choice {
                    candidate_id,
                    ranked: ranked_ids,
                    confidence,
                },
                raw_confidence,
            })
        }
        ProviderOutput::Score(output) => {
            if !matches!(
                contract.score_semantics,
                ScoreSemantics::BoundedScore { .. }
            ) {
                reasons.push(ReasonCode::TypeMismatch);
            }
            let (min, max) = match &contract.score_semantics {
                ScoreSemantics::BoundedScore { min, max } => (*min, *max),
                _ => (f64::NEG_INFINITY, f64::INFINITY),
            };
            let mut seen = BTreeSet::new();
            let mut scored = Vec::new();
            for item in &output.scored {
                if !known.contains(item.candidate_id.as_str()) {
                    reasons.push(ReasonCode::UnknownCandidate);
                }
                if !seen.insert(item.candidate_id.as_str()) {
                    reasons.push(ReasonCode::DuplicateCandidate);
                }
                match item.score {
                    None => reasons.push(ReasonCode::InvalidOutput),
                    Some(score) if !score.is_finite() => reasons.push(ReasonCode::NonFiniteValue),
                    Some(score) if score < min || score > max => {
                        reasons.push(ReasonCode::OutOfRange)
                    }
                    Some(score) => scored.push((item.candidate_id.clone(), score)),
                }
            }
            if output.scored.is_empty() {
                reasons.push(ReasonCode::InvalidOutput);
            }
            let missing: Vec<String> = request
                .candidates
                .iter()
                .filter(|candidate| !seen.contains(candidate.id.as_str()))
                .map(|candidate| candidate.id.clone())
                .collect();
            if !missing.is_empty() && !allow_partial {
                reasons.push(ReasonCode::MissingCandidate);
            }
            scored.sort_by(|left, right| {
                right
                    .1
                    .total_cmp(&left.1)
                    .then_with(|| left.0.cmp(&right.0))
            });
            Some(Validated {
                recommendation: Recommendation::Score { scores: scored },
                raw_confidence: result.claimed_confidence,
            })
        }
        ProviderOutput::Binary(output) => {
            if !matches!(contract.score_semantics, ScoreSemantics::BinaryProbability) {
                reasons.push(ReasonCode::TypeMismatch);
            }
            let Some(label) = output.label else {
                reasons.push(ReasonCode::InvalidOutput);
                return None;
            };
            if let Some(score) = output.score {
                if !score.is_finite() {
                    reasons.push(ReasonCode::NonFiniteValue);
                } else if !(0.0..=1.0).contains(&score) {
                    reasons.push(ReasonCode::OutOfRange);
                }
            }
            let raw_confidence = output.score.or(result.claimed_confidence);
            let confidence = raw_confidence.map(|value| value.clamp(0.0, 1.0));
            Some(Validated {
                recommendation: Recommendation::Binary {
                    positive: label,
                    confidence,
                },
                raw_confidence,
            })
        }
    }
}

/// Tracks whether a fallback has already been used, preventing loops.
#[derive(Debug, Clone, Default)]
pub struct FallbackState {
    used: bool,
}

impl FallbackState {
    /// Fresh state with no fallback spent.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a fallback already ran for this request.
    pub fn used(&self) -> bool {
        self.used
    }

    /// Resolve the fallback action for one outcome. Returns `None` when the
    /// outcome is recommended or a fallback already ran (no recursive retry).
    pub fn resolve(
        &mut self,
        contract: &DecisionContract,
        outcome: DecisionOutcome,
    ) -> Option<FallbackAction> {
        if outcome == DecisionOutcome::Recommended || self.used {
            return None;
        }
        self.used = true;
        Some(contract.policy.fallback)
    }
}

/// Policy disposition for a recommendation under an adoption mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptionMode {
    /// Shadow: record only, never change caller behaviour.
    Shadow,
    /// Feature-flagged adoption: adopt only when the contract allows it.
    Flagged,
}

/// Compute the disposition a record should carry.
pub fn disposition_for(
    contract: &DecisionContract,
    outcome: DecisionOutcome,
    mode: AdoptionMode,
) -> PolicyDisposition {
    if outcome != DecisionOutcome::Recommended {
        return PolicyDisposition::Rejected;
    }
    match mode {
        AdoptionMode::Shadow => PolicyDisposition::ShadowOnly,
        AdoptionMode::Flagged if contract.policy.allows_auto_adoption => {
            PolicyDisposition::AutoAdopted
        }
        AdoptionMode::Flagged => PolicyDisposition::DeferredToPolicy,
    }
}

/// Candidate ids in a provider result's choice ranking.
pub fn ranked_candidate_ids(result: &ProviderResult) -> Vec<String> {
    match &result.output {
        ProviderOutput::Choice(output) => output
            .ranked
            .iter()
            .map(|item: &CandidateScore| item.candidate_id.clone())
            .collect(),
        _ => Vec::new(),
    }
}
