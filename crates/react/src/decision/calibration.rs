//! Calibration profiles, threshold profiles and offline metrics.

use serde::{Deserialize, Serialize};

use super::types::{ContractRef, DecisionContractId, DecisionContractVersion, DecisionError};

fn logit(probability: f64) -> f64 {
    let clamped = probability.clamp(1e-6, 1.0 - 1e-6);
    (clamped / (1.0 - clamped)).ln()
}

fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x).exp())
}

/// A calibration profile fitted offline for one (task, provider, model, version).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationProfile {
    /// Stable profile identifier.
    pub profile_id: String,
    /// Contract id the profile was fitted for.
    pub contract_id: DecisionContractId,
    /// Contract version the profile was fitted for.
    pub contract_version: DecisionContractVersion,
    /// Provider id.
    pub provider_id: String,
    /// Model id.
    pub model_id: String,
    /// Model version.
    pub model_version: String,
    /// Labelled samples the profile was fitted on.
    pub sample_count: u32,
    /// Fitted expected calibration error.
    pub ece: f64,
    /// Fitted Brier score.
    pub brier: f64,
    /// Temperature used to calibrate a raw probability toward truth; `1.0`
    /// leaves it unchanged, values above 1 soften overconfident outputs.
    pub temperature: f64,
    /// When the profile was created (ms since epoch).
    pub created_at_ms: u64,
    /// Optional absolute expiry (ms since epoch).
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
    /// Set by monitoring when input/output distribution drifted.
    #[serde(default)]
    pub drift_detected: bool,
}

impl CalibrationProfile {
    /// Apply the temperature mapping to a raw probability in `[0, 1]`.
    pub fn calibrate(&self, raw: f64) -> f64 {
        if self.temperature <= 0.0 || !self.temperature.is_finite() {
            return raw.clamp(0.0, 1.0);
        }
        sigmoid(logit(raw) / self.temperature)
    }

    /// True when the profile expired or drifted.
    pub fn is_stale(&self, now_ms: u64) -> bool {
        self.drift_detected || self.expires_at_ms.is_some_and(|expires| now_ms >= expires)
    }

    /// Whether the profile matches a contract/provider/model triple.
    pub fn matches(
        &self,
        contract: &ContractRef,
        provider_id: &str,
        model_id: &str,
        model_version: &str,
    ) -> bool {
        self.contract_id == contract.id
            && self.contract_version == contract.version
            && self.provider_id == provider_id
            && self.model_id == model_id
            && self.model_version == model_version
    }
}

/// Outcome of a calibration lookup.
#[derive(Debug, Clone, PartialEq)]
pub enum CalibrationLookup {
    /// A fresh, sufficiently sampled profile applies.
    Calibrated(CalibrationProfile),
    /// No profile exists for this key.
    Uncalibrated,
    /// A profile exists but has fewer samples than required.
    InsufficientData {
        /// Samples available.
        sample_count: u32,
        /// Samples required.
        required: u32,
    },
    /// A profile exists but expired or drifted.
    Stale(String),
}

/// Table of calibration profiles keyed by contract/provider/model/version.
#[derive(Debug, Clone, Default)]
pub struct CalibrationTable {
    profiles: Vec<CalibrationProfile>,
}

impl CalibrationTable {
    /// Empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or replace a profile for its exact key.
    pub fn insert(&mut self, profile: CalibrationProfile) -> Result<(), DecisionError> {
        if profile.sample_count == 0 {
            return Err(DecisionError::Evaluation(
                "calibration profile needs at least one sample".into(),
            ));
        }
        if !(0.0..=1.0).contains(&profile.ece) || !(0.0..=1.0).contains(&profile.brier) {
            return Err(DecisionError::Evaluation(
                "ece and brier must be within [0, 1]".into(),
            ));
        }
        self.profiles.retain(|existing| {
            !existing.matches(
                &ContractRef {
                    id: profile.contract_id.clone(),
                    version: profile.contract_version,
                },
                &profile.provider_id,
                &profile.model_id,
                &profile.model_version,
            )
        });
        self.profiles.push(profile);
        Ok(())
    }

    /// Look up the profile for one key.
    pub fn lookup(
        &self,
        contract: &ContractRef,
        provider_id: &str,
        model_id: &str,
        model_version: &str,
        min_samples: u32,
        now_ms: u64,
    ) -> CalibrationLookup {
        let Some(profile) = self
            .profiles
            .iter()
            .find(|profile| profile.matches(contract, provider_id, model_id, model_version))
        else {
            return CalibrationLookup::Uncalibrated;
        };
        if profile.sample_count < min_samples.max(1) {
            return CalibrationLookup::InsufficientData {
                sample_count: profile.sample_count,
                required: min_samples.max(1),
            };
        }
        if profile.is_stale(now_ms) {
            return CalibrationLookup::Stale(profile.profile_id.clone());
        }
        CalibrationLookup::Calibrated(profile.clone())
    }

    /// Mark a profile as drifted; the next lookup reports it stale.
    pub fn mark_drifted(&mut self, profile_id: &str) -> bool {
        match self
            .profiles
            .iter_mut()
            .find(|profile| profile.profile_id == profile_id)
        {
            Some(profile) => {
                profile.drift_detected = true;
                true
            }
            None => false,
        }
    }

    /// Number of stored profiles.
    pub fn len(&self) -> usize {
        self.profiles.len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }
}

/// A threshold profile fitted offline for one contract and optional provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThresholdProfile {
    /// Stable profile id.
    pub id: String,
    /// Contract id.
    pub contract_id: DecisionContractId,
    /// Contract version.
    pub contract_version: DecisionContractVersion,
    /// Optional provider narrowing.
    #[serde(default)]
    pub provider_id: Option<String>,
    /// Optional model narrowing.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Optional model version narrowing.
    #[serde(default)]
    pub model_version: Option<String>,
    /// Confidence threshold that must be met to recommend.
    pub min_confidence: f64,
    /// Labelled samples the threshold was fitted on.
    pub sample_count: u32,
    /// Fitted calibration error at the threshold, when known.
    #[serde(default)]
    pub ece: Option<f64>,
    /// Creation time (ms since epoch).
    pub created_at_ms: u64,
    /// Optional absolute expiry (ms since epoch).
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
}

impl ThresholdProfile {
    /// Whether the profile is expired at `now_ms`.
    pub fn is_stale(&self, now_ms: u64) -> bool {
        self.expires_at_ms.is_some_and(|expires| now_ms >= expires)
    }
}

/// Threshold lookup result.
#[derive(Debug, Clone, PartialEq)]
pub enum ThresholdLookup<'a> {
    /// Most specific fresh profile.
    Valid(&'a ThresholdProfile),
    /// A matching profile exists but is expired.
    Stale(&'a ThresholdProfile),
    /// No matching profile.
    Missing,
}

/// Table of threshold profiles with specificity-ordered selection.
#[derive(Debug, Clone, Default)]
pub struct ThresholdTable {
    profiles: Vec<ThresholdProfile>,
}

impl ThresholdTable {
    /// Empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a threshold profile, replacing one with the same id.
    pub fn insert(&mut self, profile: ThresholdProfile) -> Result<(), DecisionError> {
        if !(0.0..=1.0).contains(&profile.min_confidence) {
            return Err(DecisionError::Evaluation(
                "threshold min_confidence must be within [0, 1]".into(),
            ));
        }
        self.profiles.retain(|existing| existing.id != profile.id);
        self.profiles.push(profile);
        Ok(())
    }

    /// Select the most specific profile for a decision key.
    pub fn select<'a>(
        &'a self,
        contract: &ContractRef,
        provider_id: &str,
        model_id: &str,
        model_version: &str,
        min_samples: u32,
        now_ms: u64,
    ) -> ThresholdLookup<'a> {
        let mut matching: Vec<&ThresholdProfile> = self
            .profiles
            .iter()
            .filter(|profile| {
                profile.contract_id == contract.id
                    && profile.contract_version == contract.version
                    && profile
                        .provider_id
                        .as_deref()
                        .is_none_or(|value| value == provider_id)
                    && profile
                        .model_id
                        .as_deref()
                        .is_none_or(|value| value == model_id)
                    && profile
                        .model_version
                        .as_deref()
                        .is_none_or(|value| value == model_version)
                    && profile.sample_count >= min_samples.max(1)
            })
            .collect();
        matching.sort_by_key(|profile| std::cmp::Reverse(specificity(profile)));
        match matching.into_iter().next() {
            Some(profile) if profile.is_stale(now_ms) => ThresholdLookup::Stale(profile),
            Some(profile) => ThresholdLookup::Valid(profile),
            None => ThresholdLookup::Missing,
        }
    }
}

fn specificity(profile: &ThresholdProfile) -> u8 {
    u8::from(profile.provider_id.is_some())
        + u8::from(profile.model_id.is_some())
        + u8::from(profile.model_version.is_some())
}

/// One reliability-diagram bin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReliabilityBin {
    /// Lower bound of the confidence bin.
    pub lower: f64,
    /// Upper bound of the confidence bin.
    pub upper: f64,
    /// Predictions that fell in this bin.
    pub count: u32,
    /// Mean confidence in the bin.
    pub mean_confidence: f64,
    /// Observed positive fraction in the bin.
    pub accuracy: f64,
}

/// One labelled confidence/outcome sample for offline metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationSample {
    /// Confidence assumed by the provider/system in `[0, 1]`.
    pub confidence: f64,
    /// Whether the prediction was correct.
    pub correct: bool,
}

/// Offline calibration metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationMetrics {
    /// Number of samples.
    pub sample_count: u32,
    /// Expected calibration error.
    pub ece: f64,
    /// Brier score.
    pub brier: f64,
    /// Reliability diagram bins.
    pub reliability: Vec<ReliabilityBin>,
}

/// Compute ECE, Brier score and reliability bins.
pub fn compute_calibration(
    samples: &[CalibrationSample],
    bins: usize,
) -> Result<CalibrationMetrics, DecisionError> {
    let bins = bins.max(1);
    if samples.is_empty() {
        return Err(DecisionError::Evaluation(
            "calibration needs at least one sample".into(),
        ));
    }
    let mut counts = vec![0u32; bins];
    let mut conf_sums = vec![0.0f64; bins];
    let mut correct_sums = vec![0u32; bins];
    let mut brier_sum = 0.0f64;
    for sample in samples {
        if !(0.0..=1.0).contains(&sample.confidence) || !sample.confidence.is_finite() {
            return Err(DecisionError::Evaluation(
                "sample confidence must be finite and within [0, 1]".into(),
            ));
        }
        let mut index = (sample.confidence * bins as f64).floor() as usize;
        if index >= bins {
            index = bins - 1;
        }
        counts[index] += 1;
        conf_sums[index] += sample.confidence;
        if sample.correct {
            correct_sums[index] += 1;
        }
        let outcome = if sample.correct { 1.0 } else { 0.0 };
        brier_sum += (sample.confidence - outcome).powi(2);
    }
    let total = samples.len() as f64;
    let mut ece = 0.0;
    let mut reliability = Vec::new();
    for index in 0..bins {
        let count = counts[index];
        let lower = index as f64 / bins as f64;
        let upper = (index + 1) as f64 / bins as f64;
        if count == 0 {
            reliability.push(ReliabilityBin {
                lower,
                upper,
                count,
                mean_confidence: 0.0,
                accuracy: 0.0,
            });
            continue;
        }
        let mean_confidence = conf_sums[index] / count as f64;
        let accuracy = correct_sums[index] as f64 / count as f64;
        ece += (count as f64 / total) * (mean_confidence - accuracy).abs();
        reliability.push(ReliabilityBin {
            lower,
            upper,
            count,
            mean_confidence,
            accuracy,
        });
    }
    Ok(CalibrationMetrics {
        sample_count: samples.len() as u32,
        ece,
        brier: brier_sum / total,
        reliability,
    })
}

/// Constraints used when fitting a confidence threshold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ThresholdFitConstraints {
    /// Minimum precision (accuracy among accepted predictions).
    pub min_precision: f64,
    /// Maximum false acceptance rate among accepted predictions.
    pub max_false_acceptance: f64,
    /// Minimum fraction of samples accepted (coverage).
    pub min_coverage: f64,
    /// Optional hard cap on threshold.
    pub max_threshold: Option<f64>,
}

impl Default for ThresholdFitConstraints {
    fn default() -> Self {
        Self {
            min_precision: 0.8,
            max_false_acceptance: 0.2,
            min_coverage: 0.0,
            max_threshold: None,
        }
    }
}

/// One fitted threshold candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThresholdFit {
    /// Fitted threshold.
    pub threshold: f64,
    /// Accepted/selected samples at this threshold.
    pub accepted: u32,
    /// Fraction of samples accepted.
    pub coverage: f64,
    /// Accuracy among accepted samples.
    pub precision: f64,
    /// False acceptance rate among accepted samples.
    pub false_acceptance: f64,
    /// Total samples considered.
    pub sample_count: u32,
}

/// Fit the lowest threshold satisfying the constraints; `None` when no
/// threshold meets them.
pub fn fit_threshold(
    samples: &[CalibrationSample],
    constraints: &ThresholdFitConstraints,
) -> Option<ThresholdFit> {
    if samples.is_empty() {
        return None;
    }
    let mut thresholds: Vec<f64> = samples.iter().map(|sample| sample.confidence).collect();
    thresholds.sort_by(f64::total_cmp);
    thresholds.dedup_by(|left, right| left.total_cmp(right) == std::cmp::Ordering::Equal);
    let mut best: Option<ThresholdFit> = None;
    for threshold in thresholds {
        if constraints.max_threshold.is_some_and(|max| threshold > max) {
            continue;
        }
        let accepted: Vec<&CalibrationSample> = samples
            .iter()
            .filter(|sample| sample.confidence >= threshold)
            .collect();
        if accepted.is_empty() {
            continue;
        }
        let count = accepted.len() as f64;
        let correct = accepted.iter().filter(|sample| sample.correct).count() as f64;
        let precision = correct / count;
        let false_acceptance = 1.0 - precision;
        let coverage = count / samples.len() as f64;
        if precision + 1e-12 >= constraints.min_precision
            && false_acceptance <= constraints.max_false_acceptance + 1e-12
            && coverage + 1e-12 >= constraints.min_coverage
            && best.is_none()
        {
            best = Some(ThresholdFit {
                threshold,
                accepted: accepted.len() as u32,
                coverage,
                precision,
                false_acceptance,
                sample_count: samples.len() as u32,
            });
        }
    }
    best
}
