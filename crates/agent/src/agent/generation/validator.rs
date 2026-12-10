//! Last-line validation of policy advice (issue #466).
//!
//! The validator is deliberately narrow: it is not a second policy. It checks
//! only what a policy could get wrong on its own -
//!
//! - the value names the parameter it was filed under (no silent rewriting),
//! - the parameter is one the round allows,
//! - the model is known to accept the parameter at all,
//! - the value survives the request's declared bounds and enums.
//!
//! Anything that depends on the *request's own* values is the conflict
//! resolver's job, not this module's.

use super::context::{Capability, ModelCapabilities, Param};
use super::coordinator::{Candidate, Merge};
use super::proposal::ProposedValue;

/// Why a candidate was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// The candidate's value belongs to a different parameter.
    ParamMismatch,
    /// The round had not opened that parameter.
    NotAllowed,
    /// The model declares that it does not accept the parameter.
    CapabilityUnsupported,
    /// Nothing declares whether the model accepts the parameter, so it must
    /// not be set: an unknown capability reads as "not settable", never as a
    /// guess.
    CapabilityUnknown,
    /// The value is outside the declared bounds or enum.
    OutOfRange,
}

impl Rejection {
    /// The stable audit name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Rejection::ParamMismatch => "param-mismatch",
            Rejection::NotAllowed => "not-allowed",
            Rejection::CapabilityUnsupported => "capability-unsupported",
            Rejection::CapabilityUnknown => "capability-unknown",
            Rejection::OutOfRange => "out-of-range",
        }
    }

    /// A one-line reason for the audit record.
    pub fn reason(&self, param: Param) -> String {
        match self {
            Rejection::ParamMismatch => {
                format!(
                    "{} advice carried a value for another parameter",
                    param.as_str()
                )
            }
            Rejection::NotAllowed => {
                format!("{} was not open for advice this round", param.as_str())
            }
            Rejection::CapabilityUnsupported => {
                format!("the model declares it does not accept {}", param.as_str())
            }
            Rejection::CapabilityUnknown => format!(
                "nothing declares whether the model accepts {}",
                param.as_str()
            ),
            Rejection::OutOfRange => {
                format!("{} advice was outside the declared bounds", param.as_str())
            }
        }
    }
}

/// One rejected candidate, kept for the audit trail.
#[derive(Debug, Clone)]
pub struct Rejected {
    /// The parameter the candidate was filed under.
    pub param: Param,
    /// The advising policy.
    pub policy: String,
    /// Why it was rejected.
    pub rejection: Rejection,
}

/// The bounds a request declares for its samplers.
#[derive(Debug, Clone, Copy)]
pub struct ValidationBounds {
    /// Lowest accepted temperature, and the domain the model accepts at all.
    pub temperature_min: f32,
    /// Highest accepted temperature.
    pub temperature_max: f32,
    /// Whether the request may carry a reasoning effort the model does not
    /// advertise. Set from the model's capability profile at assembly.
    pub allows_unadvertised_effort: bool,
    /// The efforts the model advertises.
    pub advertised_efforts: &'static [react::llm::ReasoningEffort],
}

impl Default for ValidationBounds {
    fn default() -> Self {
        Self {
            temperature_min: 0.0,
            temperature_max: 2.0,
            allows_unadvertised_effort: false,
            advertised_efforts: &[
                react::llm::ReasoningEffort::Low,
                react::llm::ReasoningEffort::Medium,
                react::llm::ReasoningEffort::High,
            ],
        }
    }
}

impl ValidationBounds {
    /// Bounds for a model that advertises exactly `advertised_efforts`.
    pub fn advertising(advertised_efforts: &'static [react::llm::ReasoningEffort]) -> Self {
        Self {
            advertised_efforts,
            ..Self::default()
        }
    }

    fn temperature_ok(&self, value: f32) -> bool {
        // A NaN or infinite temperature would be sent verbatim to a provider;
        // the domain check rejects both.
        value.is_finite() && (self.temperature_min..=self.temperature_max).contains(&value)
    }

    fn effort_ok(&self, value: react::llm::ReasoningEffort) -> bool {
        self.allows_unadvertised_effort || self.advertised_efforts.contains(&value)
    }
}

/// One parameter's accepted advice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Validated {
    /// An accepted temperature.
    Temperature(f32),
    /// An accepted reasoning effort.
    ReasoningEffort(react::llm::ReasoningEffort),
}

impl Validated {
    /// The parameter this value belongs to.
    pub fn param(&self) -> Param {
        match self {
            Validated::Temperature(_) => Param::Temperature,
            Validated::ReasoningEffort(_) => Param::ReasoningEffort,
        }
    }

    /// The value as audit text (`"0.2"`, `"high"`), formatted only when a
    /// record is written.
    pub fn describe(&self) -> String {
        match self {
            Validated::Temperature(value) => format!("{value}"),
            Validated::ReasoningEffort(effort) => effort.as_str().to_string(),
        }
    }
}

/// The round's accepted advice plus everything that was thrown away.
#[derive(Debug, Clone, Default)]
pub struct ValidatedMerge {
    /// The accepted temperature.
    pub temperature: Option<Candidate>,
    /// The accepted reasoning effort.
    pub reasoning_effort: Option<Candidate>,
    /// The rejected candidates, in merge order.
    pub rejected: Vec<Rejected>,
}

impl ValidatedMerge {
    /// The winning candidate for `param`, before it is turned into a value.
    pub fn candidate(&self, param: Param) -> Option<&Candidate> {
        match param {
            Param::Temperature => self.temperature.as_ref(),
            Param::ReasoningEffort => self.reasoning_effort.as_ref(),
        }
    }

    /// The accepted value for `param`.
    pub fn value(&self, param: Param) -> Option<Validated> {
        match param {
            Param::Temperature => self.temperature.as_ref().and_then(|c| match c.value {
                ProposedValue::Temperature(value) => Some(Validated::Temperature(value)),
                ProposedValue::ReasoningEffort(_) => None,
            }),
            Param::ReasoningEffort => self.reasoning_effort.as_ref().and_then(|c| match c.value {
                ProposedValue::ReasoningEffort(value) => Some(Validated::ReasoningEffort(value)),
                ProposedValue::Temperature(_) => None,
            }),
        }
    }

    /// Whether the round accepted nothing at all.
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none() && self.reasoning_effort.is_none()
    }
}

/// Validates a merge against the round's permissions and the request's bounds.
pub struct PolicyValidator {
    allowed: Vec<Param>,
    bounds: ValidationBounds,
    capabilities: ModelCapabilities,
}

impl PolicyValidator {
    /// A validator for a round that opened `allowed`, under `bounds`, for a
    /// model whose parameter support is `capabilities`.
    pub fn new(
        allowed: impl IntoIterator<Item = Param>,
        bounds: ValidationBounds,
        capabilities: ModelCapabilities,
    ) -> Self {
        Self {
            allowed: allowed.into_iter().collect(),
            bounds,
            capabilities,
        }
    }

    /// The parameters this round opened.
    pub fn allowed(&self) -> &[Param] {
        &self.allowed
    }

    /// The model support this validator enforces.
    pub fn capabilities(&self) -> ModelCapabilities {
        self.capabilities
    }

    /// Why the model's declared support blocks `param`, if it does.
    fn capability_refusal(&self, param: Param) -> Option<Rejection> {
        match self.capabilities.of(param) {
            Capability::Supported => None,
            Capability::Unsupported => Some(Rejection::CapabilityUnsupported),
            Capability::Unknown => Some(Rejection::CapabilityUnknown),
        }
    }

    /// Validate every winning candidate.
    pub fn validate(&self, merged: &Merge) -> ValidatedMerge {
        let mut out = ValidatedMerge::default();
        if let Some(candidate) = merged.temperature.as_ref() {
            self.check(Param::Temperature, candidate, &mut out);
        }
        if let Some(candidate) = merged.reasoning_effort.as_ref() {
            self.check(Param::ReasoningEffort, candidate, &mut out);
        }
        out
    }

    fn check(&self, param: Param, candidate: &Candidate, out: &mut ValidatedMerge) {
        let accepts = match (param, &candidate.value) {
            (Param::Temperature, ProposedValue::Temperature(value)) => {
                if !self.allowed.contains(&Param::Temperature) {
                    Err(Rejection::NotAllowed)
                } else if let Some(refusal) = self.capability_refusal(Param::Temperature) {
                    Err(refusal)
                } else if !self.bounds.temperature_ok(*value) {
                    Err(Rejection::OutOfRange)
                } else {
                    Ok(())
                }
            }
            (Param::ReasoningEffort, ProposedValue::ReasoningEffort(value)) => {
                if !self.allowed.contains(&Param::ReasoningEffort) {
                    Err(Rejection::NotAllowed)
                } else if let Some(refusal) = self.capability_refusal(Param::ReasoningEffort) {
                    Err(refusal)
                } else if !self.bounds.effort_ok(*value) {
                    Err(Rejection::OutOfRange)
                } else {
                    Ok(())
                }
            }
            // The value names another parameter than the slot it was filed in.
            _ => Err(Rejection::ParamMismatch),
        };
        match accepts {
            Ok(()) => match param {
                Param::Temperature => out.temperature = Some(candidate.clone()),
                Param::ReasoningEffort => out.reasoning_effort = Some(candidate.clone()),
            },
            Err(rejection) => out.rejected.push(Rejected {
                param,
                policy: candidate.policy.clone(),
                rejection,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use react::llm::ReasoningEffort;

    use super::*;

    fn candidate(_param: Param, value: ProposedValue) -> Candidate {
        Candidate {
            value,
            policy: "test".to_string(),
            priority: 10,
            explanation: "test",
        }
    }

    fn merge_temperature(value: f32) -> Merge {
        Merge {
            temperature: Some(candidate(
                Param::Temperature,
                ProposedValue::Temperature(value),
            )),
            ..Default::default()
        }
    }

    fn everything() -> PolicyValidator {
        PolicyValidator::new(
            Param::ALL,
            ValidationBounds::default(),
            ModelCapabilities::SUPPORTED,
        )
    }

    #[test]
    fn a_value_inside_the_bounds_is_accepted() {
        let validated = everything().validate(&merge_temperature(0.35));
        assert_eq!(
            validated.value(Param::Temperature),
            Some(Validated::Temperature(0.35))
        );
        assert!(validated.rejected.is_empty());
    }

    #[test]
    fn a_value_outside_the_bounds_is_rejected_not_clamped() {
        // Clamping would silently change what the policy advised; a rejection
        // keeps the request's own value and records why.
        let validated = everything().validate(&merge_temperature(9.0));
        assert!(validated.temperature.is_none());
        assert_eq!(validated.rejected.len(), 1);
        assert_eq!(validated.rejected[0].rejection, Rejection::OutOfRange);
    }

    #[test]
    fn a_nan_temperature_is_rejected() {
        let validated = everything().validate(&merge_temperature(f32::NAN));
        assert!(validated.temperature.is_none());
        assert_eq!(validated.rejected[0].rejection, Rejection::OutOfRange);
    }

    #[test]
    fn an_unknown_capability_is_not_settable() {
        // The safe default: nothing declares support, so advice about the
        // parameter is refused rather than guessed at.
        let validator = PolicyValidator::new(
            Param::ALL,
            ValidationBounds::default(),
            ModelCapabilities::default(),
        );
        let validated = validator.validate(&merge_temperature(0.2));
        assert!(validated.temperature.is_none());
        assert_eq!(
            validated.rejected[0].rejection,
            Rejection::CapabilityUnknown
        );
        assert_eq!(
            validated.rejected[0].rejection.as_str(),
            "capability-unknown"
        );
    }

    #[test]
    fn an_unsupported_capability_is_refused_with_its_own_reason() {
        // A declaration outranks an inference, so a model that says "no
        // temperature" is refused even though the request carries one.
        let validator = PolicyValidator::new(
            Param::ALL,
            ValidationBounds::default(),
            ModelCapabilities {
                temperature: Capability::Unsupported,
                reasoning_effort: Capability::Supported,
            },
        );
        let validated = validator.validate(&merge_temperature(0.2));
        assert!(validated.temperature.is_none());
        assert_eq!(
            validated.rejected[0].rejection,
            Rejection::CapabilityUnsupported
        );
        assert!(
            validated.rejected[0]
                .rejection
                .reason(Param::Temperature)
                .contains("does not accept")
        );
    }

    #[test]
    fn only_an_unknown_capability_is_upgraded_by_a_sent_value() {
        let decided = ModelCapabilities {
            temperature: Capability::Unsupported,
            reasoning_effort: Capability::Unknown,
        };
        // Temperature stays refused even though it is on the wire.
        assert_eq!(
            decided.with_sent(true, true).of(Param::Temperature),
            Capability::Unsupported
        );
        // The unknown one is proven by the request carrying it.
        assert_eq!(
            decided.with_sent(true, true).of(Param::ReasoningEffort),
            Capability::Supported
        );
        // Nothing sent, nothing proven.
        assert_eq!(
            ModelCapabilities::default()
                .with_sent(false, false)
                .of(Param::Temperature),
            Capability::Unknown
        );
    }

    #[test]
    fn a_parameter_the_round_did_not_open_is_rejected() {
        let validator = PolicyValidator::new(
            [Param::ReasoningEffort],
            ValidationBounds::default(),
            ModelCapabilities::SUPPORTED,
        );
        let validated = validator.validate(&merge_temperature(0.2));
        assert!(validated.temperature.is_none());
        assert_eq!(validated.rejected[0].rejection, Rejection::NotAllowed);
    }

    #[test]
    fn a_value_filed_under_the_wrong_parameter_is_a_mismatch() {
        let merged = Merge {
            temperature: Some(candidate(
                Param::Temperature,
                ProposedValue::ReasoningEffort(ReasoningEffort::High),
            )),
            ..Default::default()
        };
        let validated = everything().validate(&merged);
        assert!(validated.temperature.is_none());
        assert_eq!(validated.rejected[0].rejection, Rejection::ParamMismatch);
        assert!(
            validated.rejected[0]
                .rejection
                .reason(Param::Temperature)
                .contains("temperature")
        );
    }

    #[test]
    fn an_unadvertised_effort_is_rejected_unless_the_model_allows_it() {
        let merged = Merge {
            reasoning_effort: Some(candidate(
                Param::ReasoningEffort,
                ProposedValue::ReasoningEffort(ReasoningEffort::None),
            )),
            ..Default::default()
        };
        static ADVERTISED: [ReasoningEffort; 3] = [
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ];
        let strict = PolicyValidator::new(
            Param::ALL,
            ValidationBounds::advertising(&ADVERTISED),
            ModelCapabilities::SUPPORTED,
        );
        assert!(strict.validate(&merged).reasoning_effort.is_none());
        assert_eq!(
            strict.validate(&merged).rejected[0].rejection,
            Rejection::OutOfRange
        );

        let permissive = PolicyValidator::new(
            Param::ALL,
            ValidationBounds {
                allows_unadvertised_effort: true,
                ..ValidationBounds::advertising(&ADVERTISED)
            },
            ModelCapabilities::SUPPORTED,
        );
        assert_eq!(
            permissive.validate(&merged).value(Param::ReasoningEffort),
            Some(Validated::ReasoningEffort(ReasoningEffort::None))
        );
    }
}
