//! Mode, write-back and the decision record (issue #466, Phase 0+1).
//!
//! Two modes ship, and nothing else:
//!
//! - [`Mode::Off`] - the default. The pipeline is not entered at all: no
//!   context is built, no policy runs, and the request is byte-for-byte the
//!   one the host assembled.
//! - [`Mode::Observe`] - the closed loop runs end to end and the record says
//!   exactly what *would* have changed, but the request is left untouched.
//!
//! Adaptive behaviour is deliberately absent: this phase exists to prove the
//! pipeline and measure it, not to let it act. Because `Observe` never writes,
//! the mode cannot change a model call in any way - which is what makes it
//! safe to leave running in a released build.
//!
//! The write-back function here is the only place a validated value may be
//! written into a request, and it is not called in this phase; it exists so the
//! rule (only an accepted value, only an open parameter, never a clamped or a
//! reader-owned one) lives with the validator instead of being re-derived when
//! Adaptive arrives.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use react::llm::{ActionIntent, LlmRequest};

use super::context::{Param, PolicyContext};
use super::coordinator::{Delivered, PolicyCoordinator, PolicyFailure};
use super::provider::PolicySet;
use super::validator::{PolicyValidator, Rejected, Validated, ValidationBounds};

/// Whether the generation-policy pipeline runs for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Nothing runs.
    #[default]
    Off,
    /// The pipeline runs and records; the request is not modified.
    Observe,
}

impl Mode {
    /// The configuration/audit name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Observe => "observe",
        }
    }

    /// Parse a configuration value. Unknown names are rejected rather than
    /// defaulted, so a typo cannot silently turn a policy on.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Mode::Off),
            "observe" => Some(Mode::Observe),
            _ => None,
        }
    }

    /// Whether the pipeline runs at all.
    pub fn is_active(&self) -> bool {
        matches!(self, Mode::Observe)
    }
}

/// One parameter the round would have changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// The parameter.
    pub param: Param,
    /// The value the request carries now, as audit text (`"none"` when unsent).
    pub from: String,
    /// The value the policy advised.
    pub to: String,
    /// The advising policy.
    pub policy: String,
}

/// One parameter the round accepted, whether or not it changes anything.
#[derive(Debug, Clone, PartialEq)]
pub struct Accepted {
    /// The parameter.
    pub param: Param,
    /// The accepted value, as audit text.
    pub value: String,
    /// The advising policy.
    pub policy: String,
    /// The suggestion's explanation code.
    pub explanation: &'static str,
}

/// Everything one observed round produced.
#[derive(Debug, Clone)]
pub struct Decision {
    /// The mode this decision was taken under.
    pub mode: Mode,
    /// The correlation id of the send this decision shaped, when the host
    /// assigned one. This is what joins an audit record to a request log line;
    /// `None` only when the caller supplied no id.
    pub request_id: Option<String>,
    /// The agent (app) name.
    pub agent: String,
    /// The model the request targets.
    pub model: String,
    /// What the turn was classified as.
    pub intent: ActionIntent,
    /// How many policies were dispatched.
    pub policies: usize,
    /// What each policy said, in dispatch order.
    pub proposals: Vec<Delivered>,
    /// The policies that panicked or ran long.
    pub failures: Vec<PolicyFailure>,
    /// The advice that survived validation.
    pub accepted: Vec<Accepted>,
    /// The advice that did not, with the reason.
    pub rejected: Vec<Rejected>,
    /// What would change if the mode were allowed to act.
    pub would_change: Vec<Change>,
    /// The round's cost.
    pub elapsed: Duration,
    /// Whether the request changed. Always false in this phase, and asserted by
    /// the tests rather than left to the reader's trust.
    pub applied: bool,
}

impl Decision {
    /// Whether the round found anything to say.
    pub fn is_quiet(&self) -> bool {
        self.proposals.is_empty() && self.failures.is_empty()
    }

    /// One line for a log or a status bar.
    pub fn summary(&self) -> String {
        if self.is_quiet() {
            return format!("{}: no policy advice", self.mode.as_str());
        }
        format!(
            "{}: {} policies, {} accepted, {} rejected, {} failures, {} would change, {:.3}ms",
            self.mode.as_str(),
            self.policies,
            self.accepted.len(),
            self.rejected.len(),
            self.failures.len(),
            self.would_change.len(),
            self.elapsed.as_secs_f64() * 1_000.0
        )
    }
}

/// A bounded, in-memory record of the most recent decisions.
///
/// Deliberately not persisted and not unbounded: the record is a diagnostic for
/// the session that produced it, and a long session must not accumulate one
/// entry per model call forever.
#[derive(Debug)]
pub struct Audit {
    recent: Mutex<VecDeque<Decision>>,
    capacity: usize,
}

/// The capacity the shipped audit keeps.
pub const DEFAULT_AUDIT_CAPACITY: usize = 32;

impl Default for Audit {
    fn default() -> Self {
        Self::new(DEFAULT_AUDIT_CAPACITY)
    }
}

impl Audit {
    /// An audit keeping at most `capacity` decisions (`0` keeps none).
    pub fn new(capacity: usize) -> Self {
        Self {
            recent: Mutex::new(VecDeque::with_capacity(capacity.min(64))),
            capacity,
        }
    }

    /// Record one decision, dropping the oldest when full.
    pub fn record(&self, decision: Decision) {
        if self.capacity == 0 {
            return;
        }
        if let Ok(mut recent) = self.recent.lock() {
            if recent.len() == self.capacity {
                recent.pop_front();
            }
            recent.push_back(decision);
        }
    }

    /// The decisions recorded so far, oldest first.
    pub fn recent(&self) -> Vec<Decision> {
        self.recent
            .lock()
            .map(|recent| recent.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The newest decision, when one was recorded.
    pub fn latest(&self) -> Option<Decision> {
        self.recent
            .lock()
            .ok()
            .and_then(|recent| recent.back().cloned())
    }

    /// Drop everything recorded (the host clears this at session end).
    pub fn clear(&self) {
        if let Ok(mut recent) = self.recent.lock() {
            recent.clear();
        }
    }

    /// How many decisions the audit holds.
    pub fn len(&self) -> usize {
        self.recent.lock().map(|recent| recent.len()).unwrap_or(0)
    }

    /// Whether nothing has been recorded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The pipeline a host mounts on an agent: mode, policy snapshot and audit.
pub struct GenerationPipeline {
    mode: RwLock<Mode>,
    coordinator: PolicyCoordinator,
    bounds: RwLock<ValidationBounds>,
    audit: Audit,
}

impl GenerationPipeline {
    /// A pipeline over one immutable policy snapshot, off until enabled.
    pub fn new(policies: Arc<PolicySet>, budget: Duration, audit_capacity: usize) -> Self {
        Self {
            mode: RwLock::new(Mode::Off),
            coordinator: PolicyCoordinator::new(policies, budget),
            bounds: RwLock::new(ValidationBounds::default()),
            audit: Audit::new(audit_capacity),
        }
    }

    /// The shipped pipeline: the fixed-rule policy, off.
    pub fn shipped() -> Self {
        let policies = PolicySet::new(vec![Arc::new(super::builtin::FixedRulePolicy::default())]);
        Self::new(
            Arc::new(policies),
            Duration::from_millis(5),
            DEFAULT_AUDIT_CAPACITY,
        )
    }

    /// Turn the pipeline on or off.
    pub fn set_mode(&self, mode: Mode) {
        if let Ok(mut slot) = self.mode.write() {
            *slot = mode;
        }
    }

    /// The current mode.
    pub fn mode(&self) -> Mode {
        self.mode.read().map(|mode| *mode).unwrap_or_default()
    }

    /// The decision record.
    pub fn audit(&self) -> &Audit {
        &self.audit
    }

    /// Narrow the accepted values to what the configured model advertises.
    ///
    /// Reachable through the shared handle the agent holds, so a host that
    /// switches model can tighten the domain without rebuilding the pipeline.
    pub fn set_bounds(&self, bounds: ValidationBounds) {
        if let Ok(mut slot) = self.bounds.write() {
            *slot = bounds;
        }
    }

    /// The accepted domain in force.
    pub fn bounds(&self) -> ValidationBounds {
        self.bounds.read().map(|bounds| *bounds).unwrap_or_default()
    }

    /// Run one round for `context` and record what it found.
    ///
    /// Returns `None` in [`Mode::Off`] without building a context or touching
    /// the audit: an off pipeline costs nothing, which is the whole point of
    /// the default.
    pub fn observe(&self, context: &PolicyContext) -> Option<Decision> {
        if !self.mode().is_active() {
            return None;
        }
        let round = self.coordinator.round(context);
        let validator = PolicyValidator::new(context.open(), self.bounds(), context.capabilities);
        let validated = validator.validate(&round.merged);
        let accepted = [
            (Param::Temperature, validated.temperature.as_ref()),
            (Param::ReasoningEffort, validated.reasoning_effort.as_ref()),
        ]
        .into_iter()
        .filter_map(|(param, candidate)| {
            let candidate = candidate?;
            Some(Accepted {
                param,
                value: candidate.value.describe(),
                policy: candidate.policy.clone(),
                explanation: candidate.explanation,
            })
        })
        .collect::<Vec<_>>();
        let would_change = [
            (Param::Temperature, validated.temperature.as_ref()),
            (Param::ReasoningEffort, validated.reasoning_effort.as_ref()),
        ]
        .into_iter()
        .filter_map(|(param, candidate)| {
            let candidate = candidate?;
            let current = current_text(context, param);
            let advised = candidate.value.describe();
            if current == advised {
                return None;
            }
            Some(Change {
                param,
                from: current,
                to: advised,
                policy: candidate.policy.clone(),
            })
        })
        .collect();
        let decision = Decision {
            mode: self.mode(),
            request_id: context.request_id.clone(),
            agent: context.agent.clone(),
            model: context.model.clone(),
            intent: context.intent,
            policies: self.coordinator.policies().len(),
            proposals: round.proposals,
            failures: round.failures,
            accepted,
            rejected: validated.rejected,
            would_change,
            elapsed: round.elapsed,
            applied: false,
        };
        self.audit.record(decision.clone());
        Some(decision)
    }
}

/// The request's current value for `param` as audit text.
///
/// An unsent parameter reads as `"none"`: the provider's own default applies, so
/// advice about it is a real change, not a no-op.
fn current_text(context: &PolicyContext, param: Param) -> String {
    match param {
        Param::Temperature => context
            .temperature
            .value
            .map(|value| format!("{value}"))
            .unwrap_or_else(|| "none".to_string()),
        Param::ReasoningEffort => context
            .reasoning_effort
            .value
            .map(|effort| effort.as_str().to_string())
            .unwrap_or_else(|| "none".to_string()),
    }
}

/// Write one validated value into a request.
///
/// Not called in this phase: `Observe` records instead of acting. It is kept
/// beside the validator because it is the only sanctioned write path, and the
/// rule it encodes - write only what validation accepted, never a raw
/// suggestion - is the invariant Adaptive will have to honour.
pub fn write_back(request: &mut LlmRequest, accepted: &Validated) {
    match accepted {
        Validated::Temperature(value) => request.temperature = Some(*value),
        Validated::ReasoningEffort(value) => request.reasoning_effort = Some(*value),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use react::llm::ReasoningEffort;

    use super::*;
    use crate::agent::generation::context::{ParamSource, RequestFacts};

    fn context(intent: ActionIntent, temperature: Option<f32>) -> PolicyContext {
        let request = LlmRequest {
            model: "test-model".to_string(),
            temperature,
            intent,
            ..Default::default()
        };
        PolicyContext::read(
            &request,
            "test-agent",
            &RequestFacts {
                allowed: Param::ALL.into_iter().collect(),
                ..Default::default()
            },
        )
    }

    fn pipeline(mode: Mode) -> GenerationPipeline {
        let pipeline = GenerationPipeline::shipped();
        pipeline.set_mode(mode);
        pipeline
    }

    #[test]
    fn mode_names_round_trip_and_reject_typos() {
        assert_eq!(Mode::from_name(" off "), Some(Mode::Off));
        assert_eq!(Mode::from_name("OBSERVE"), Some(Mode::Observe));
        assert_eq!(Mode::from_name("adaptive"), None);
        assert_eq!(Mode::from_name("on"), None);
        assert!(!Mode::Off.is_active());
        assert!(Mode::Observe.is_active());
        assert_eq!(Mode::default(), Mode::Off);
    }

    #[test]
    fn an_off_pipeline_costs_nothing_and_records_nothing() {
        let pipeline = pipeline(Mode::Off);
        assert!(
            pipeline
                .observe(&context(ActionIntent::Action, None))
                .is_none()
        );
        assert!(pipeline.audit().is_empty());
    }

    #[test]
    fn observe_records_the_change_it_would_make_without_making_it() {
        let pipeline = pipeline(Mode::Observe);
        let decision = pipeline
            .observe(&context(ActionIntent::Action, Some(0.9)))
            .expect("observe mode must produce a decision");
        assert_eq!(decision.mode, Mode::Observe);
        assert!(!decision.applied);
        assert_eq!(decision.accepted.len(), 1);
        assert_eq!(
            decision.would_change,
            vec![Change {
                param: Param::Temperature,
                from: "0.9".to_string(),
                to: "0.2".to_string(),
                policy: super::super::builtin::FixedRulePolicy::ID.to_string(),
            }]
        );
        // Observing does not touch the request: the mode cannot change a call.
        assert_eq!(pipeline.audit().len(), 1);
        assert_eq!(pipeline.audit().latest().map(|d| d.applied), Some(false));
    }

    #[test]
    fn the_decision_carries_the_request_id_it_shaped() {
        // The audit record is joined to the send by id; without it a diagnostic
        // cannot say which call a policy's advice belonged to.
        let request = LlmRequest {
            model: "test-model".to_string(),
            temperature: Some(0.9),
            intent: ActionIntent::Action,
            request_id: Some("req-7".to_string()),
            ..Default::default()
        };
        let context = PolicyContext::read(
            &request,
            "test-agent",
            &RequestFacts {
                allowed: Param::ALL.into_iter().collect(),
                ..Default::default()
            },
        );
        let decision = pipeline(Mode::Observe)
            .observe(&context)
            .expect("a decision");
        assert_eq!(decision.request_id.as_deref(), Some("req-7"));
    }

    #[test]
    fn a_value_that_already_matches_is_accepted_but_not_a_change() {
        let pipeline = pipeline(Mode::Observe);
        let decision = pipeline
            .observe(&context(ActionIntent::Action, Some(0.2)))
            .expect("a decision");
        assert_eq!(decision.accepted.len(), 1);
        assert!(
            decision.would_change.is_empty(),
            "{:?}",
            decision.would_change
        );
    }

    #[test]
    fn a_reader_set_value_is_locked_and_never_advised_on() {
        let request = LlmRequest {
            model: "test-model".to_string(),
            temperature: Some(0.9),
            intent: ActionIntent::Action,
            ..Default::default()
        };
        let context = PolicyContext::read(
            &request,
            "test-agent",
            &RequestFacts {
                temperature_source: Some(ParamSource::UserExplicit),
                allowed: Param::ALL.into_iter().collect(),
                ..Default::default()
            },
        );
        assert_eq!(context.open(), vec![Param::ReasoningEffort]);
        let pipeline = pipeline(Mode::Observe);
        let decision = pipeline.observe(&context).expect("a decision");
        assert!(decision.accepted.is_empty());
        assert!(decision.would_change.is_empty());
        assert_eq!(decision.rejected.len(), 1);
        assert_eq!(
            decision.rejected[0].rejection,
            super::super::validator::Rejection::NotAllowed
        );
    }

    #[test]
    fn an_unsent_parameter_is_not_settable_and_says_so() {
        // A parameter the request does not carry is one the host has never
        // proven the model accepts, so advice about it is refused with the
        // reason rather than sent as a guess.
        let pipeline = pipeline(Mode::Observe);
        let decision = pipeline
            .observe(&context(ActionIntent::Action, None))
            .expect("a decision");
        assert!(decision.would_change.is_empty());
        assert_eq!(decision.accepted.len(), 0);
        assert_eq!(
            decision.rejected[0].rejection,
            super::super::validator::Rejection::CapabilityUnknown
        );
    }

    #[test]
    fn a_non_action_turn_advises_nothing() {
        let pipeline = pipeline(Mode::Observe);
        let decision = pipeline
            .observe(&context(ActionIntent::Explanation, Some(0.7)))
            .expect("a decision");
        assert!(decision.accepted.is_empty());
        assert!(decision.would_change.is_empty());
        assert!(
            decision.summary().contains("no policy advice")
                || decision.summary().contains("0 accepted")
        );
    }

    #[test]
    fn the_audit_is_bounded_and_keeps_the_newest() {
        let audit = Audit::new(2);
        for index in 0..3 {
            audit.record(Decision {
                mode: Mode::Observe,
                request_id: None,
                agent: format!("agent-{index}"),
                model: "m".to_string(),
                intent: ActionIntent::Action,
                policies: 0,
                proposals: Vec::new(),
                failures: Vec::new(),
                accepted: Vec::new(),
                rejected: Vec::new(),
                would_change: Vec::new(),
                elapsed: Duration::ZERO,
                applied: false,
            });
        }
        let recent = audit.recent();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].agent, "agent-1");
        assert_eq!(recent[1].agent, "agent-2");

        let none = Audit::new(0);
        none.record(recent[0].clone());
        assert!(none.is_empty());
    }

    #[test]
    fn the_invalid_value_never_reaches_a_request() {
        // Out-of-range advice is rejected, so nothing is left to write.
        let pipeline = pipeline(Mode::Observe);
        pipeline.set_bounds(ValidationBounds {
            temperature_max: 0.1,
            ..ValidationBounds::default()
        });
        let decision = pipeline
            .observe(&context(ActionIntent::Action, Some(0.9)))
            .expect("a decision");
        assert!(decision.accepted.is_empty());
        assert_eq!(decision.rejected.len(), 1);

        // The write path itself only carries validated values.
        let mut request = LlmRequest::default();
        write_back(&mut request, &Validated::Temperature(0.2));
        assert_eq!(request.temperature, Some(0.2));
        write_back(
            &mut request,
            &Validated::ReasoningEffort(ReasoningEffort::High),
        );
        assert_eq!(request.reasoning_effort, Some(ReasoningEffort::High));
    }
}
