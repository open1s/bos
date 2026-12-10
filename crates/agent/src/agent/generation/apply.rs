//! Mode, write-back and the decision record (issue #466).
//!
//! Three modes ship, and nothing else:
//!
//! - [`Mode::Off`] - the default. The pipeline is not entered at all: no
//!   context is built, no policy runs, and the request is byte-for-byte the
//!   one the host assembled.
//! - [`Mode::Observe`] - the closed loop runs end to end and the record says
//!   exactly what *would* have changed, but the request is left untouched.
//! - [`Mode::Adaptive`] - the closed loop runs and the values that survived
//!   validation are written into the request: the same values the record
//!   names. This is the only mode that can change a model call, so it is the
//!   only one a host must ask for explicitly; the default stays `Off`.
//!
//! The write-back function here is the only place a validated value may be
//! written into a request, and only an accepted value reaches it: never a raw
//! suggestion, never a clamped value, never a reader-owned one.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use react::llm::{ActionIntent, LlmRequest};

use super::context::{Param, PolicyContext, RequestFacts};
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
    /// The pipeline runs, records, and applies the advice that passed
    /// validation.
    ///
    /// Fail-open: a policy that panics, runs past the budget, advises an
    /// out-of-bounds or capability-refused value, or advises a parameter the
    /// reader locked changes nothing, and the request keeps the value the host
    /// assembled.
    Adaptive,
}

impl Mode {
    /// The configuration/audit name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Observe => "observe",
            Mode::Adaptive => "adaptive",
        }
    }

    /// Parse a configuration value. Unknown names are rejected rather than
    /// defaulted, so a typo cannot silently turn a policy on.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Mode::Off),
            "observe" => Some(Mode::Observe),
            "adaptive" => Some(Mode::Adaptive),
            _ => None,
        }
    }

    /// Whether the pipeline runs at all.
    pub fn is_active(&self) -> bool {
        !matches!(self, Mode::Off)
    }

    /// Whether the round may write its accepted advice into the request.
    ///
    /// The one place this question is answered, so no writer has to spell the
    /// mode out again and no mode can half-apply.
    pub fn applies(&self) -> bool {
        matches!(self, Mode::Adaptive)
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
    /// The parameters this round changed ([`Mode::Adaptive`]) or would have
    /// changed under a recording mode. The same list either way, so an Observe
    /// record is an exact preview of what Adaptive does.
    pub changes: Vec<Change>,
    /// The round's cost.
    pub elapsed: Duration,
    /// Whether the request changed. True only when [`Mode::Adaptive`] wrote at
    /// least one accepted value; the tests pin that no other mode sets it.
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
            "{}: {} policies, {} accepted, {} rejected, {} failures, {} changes, {:.3}ms",
            self.mode.as_str(),
            self.policies,
            self.accepted.len(),
            self.rejected.len(),
            self.failures.len(),
            self.changes.len(),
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
    /// The host's stable decision facts: provenance, capabilities, the
    /// parameters this host allows a policy to speak about, and the
    /// configuration version those rules came from.
    ///
    /// Stored rather than passed per request because they are a property of the
    /// build, not of one send; the seam adds the per-request counts.
    facts: RwLock<RequestFacts>,
    audit: Audit,
}

impl GenerationPipeline {
    /// A pipeline over one immutable policy snapshot, off until enabled.
    pub fn new(policies: Arc<PolicySet>, budget: Duration, audit_capacity: usize) -> Self {
        Self {
            mode: RwLock::new(Mode::Off),
            coordinator: PolicyCoordinator::new(policies, budget),
            bounds: RwLock::new(ValidationBounds::default()),
            facts: RwLock::new(RequestFacts {
                allowed: Param::ALL.into_iter().collect(),
                ..RequestFacts::default()
            }),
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

    /// Replace the host's stable decision facts.
    ///
    /// Called by the host when it builds the agent, so a reader's own
    /// temperature is marked locked, a model that declares a parameter
    /// unsupported is refused, and the recorded `config_version` names the
    /// configuration the decision came from. A mode set to `Off` never reads
    /// them.
    pub fn set_facts(&self, facts: RequestFacts) {
        if let Ok(mut slot) = self.facts.write() {
            *slot = facts;
        }
    }

    /// The host's stable decision facts.
    pub fn facts(&self) -> RequestFacts {
        self.facts.read().map(|facts| facts.clone()).unwrap_or_default()
    }

    /// Run one round for `request` and record what it found.
    ///
    /// [`Mode::Observe`] records and leaves `request` untouched;
    /// [`Mode::Adaptive`] writes the accepted values back, and only those.
    ///
    /// Returns `None` in [`Mode::Off`] without building a context or touching
    /// the audit: an off pipeline costs nothing, which is the whole point of
    /// the default.
    pub fn decide(
        &self,
        request: &mut LlmRequest,
        agent: &str,
        facts: &RequestFacts,
    ) -> Option<Decision> {
        if !self.mode().is_active() {
            return None;
        }
        // The context owns copies of the identifiers and numbers it reads, so
        // holding it while `request` is written back is not a second view of
        // the request: the record always describes the values the request had
        // BEFORE the round, which is what makes the change list readable.
        let context = PolicyContext::read(request, agent, facts);
        self.run(request, &context)
    }

    fn run(&self, request: &mut LlmRequest, context: &PolicyContext) -> Option<Decision> {
        let mode = self.mode();
        let round = self.coordinator.round(context);
        let validator = PolicyValidator::new(context.open(), self.bounds(), context.capabilities);
        let validated = validator.validate(&round.merged);
        let accepted = Param::ALL
            .into_iter()
            .filter_map(|param| {
                let candidate = validated.candidate(param)?;
                Some(Accepted {
                    param,
                    value: candidate.value.describe(),
                    policy: candidate.policy.clone(),
                    explanation: candidate.explanation,
                })
            })
            .collect::<Vec<_>>();
        let changes = Param::ALL
            .into_iter()
            .filter_map(|param| {
                let candidate = validated.candidate(param)?;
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
            .collect::<Vec<_>>();
        // The single write path. Only a validated value reaches it, only under
        // a mode that may act, and only when it is not already what the request
        // sends - so `applied` cannot claim a change the wire will not see.
        let mut applied = false;
        if mode.applies() {
            for param in Param::ALL {
                let Some(value) = validated.value(param) else {
                    continue;
                };
                if current_text(context, param) == value.describe() {
                    continue;
                }
                write_back(request, &value);
                applied = true;
            }
        }
        let decision = Decision {
            mode,
            request_id: context.request_id.clone(),
            agent: context.agent.clone(),
            model: context.model.clone(),
            intent: context.intent,
            policies: self.coordinator.policies().len(),
            proposals: round.proposals,
            failures: round.failures,
            accepted,
            rejected: validated.rejected,
            changes,
            elapsed: round.elapsed,
            applied,
        };
        self.audit.record(decision.clone());
        // Observe exists so a reader can see what a policy WOULD do; a record
        // nobody can read is not an observation. Only a request a policy had
        // something to say about is logged, so a quiet step and an `off`
        // pipeline log nothing at all.
        if !decision.changes.is_empty() {
            let changes = decision
                .changes
                .iter()
                .map(|change| {
                    format!(
                        "{} {} -> {} by {}",
                        change.param.as_str(),
                        change.from,
                        change.to,
                        change.policy
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            log::info!(
                "generation policy ({}): {} {}",
                decision.mode.as_str(),
                if decision.applied {
                    "applied"
                } else {
                    "would change"
                },
                changes
            );
        }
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
/// Called only from [`GenerationPipeline::decide`], under [`Mode::Adaptive`],
/// and only for a value that passed validation and differs from what the
/// request already carries. It is the only sanctioned write path: write only
/// what validation accepted, never a raw suggestion.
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

    use super::super::builtin::{FixedRulePolicy, SHIPPED_ACTION_TEMPERATURE};
    use super::super::validator::Rejection;
    use super::*;
    use crate::agent::generation::context::{ParamSource, RequestFacts};

    fn request(intent: ActionIntent, temperature: Option<f32>) -> LlmRequest {
        LlmRequest {
            model: "test-model".to_string(),
            temperature,
            intent,
            ..Default::default()
        }
    }

    fn facts() -> RequestFacts {
        RequestFacts {
            allowed: Param::ALL.into_iter().collect(),
            ..RequestFacts::default()
        }
    }

    fn pipeline(mode: Mode) -> GenerationPipeline {
        let pipeline = GenerationPipeline::shipped();
        pipeline.set_mode(mode);
        pipeline
    }

    fn advice(from: &str) -> Change {
        Change {
            param: Param::Temperature,
            from: from.to_string(),
            to: SHIPPED_ACTION_TEMPERATURE.to_string(),
            policy: FixedRulePolicy::ID.to_string(),
        }
    }

    #[test]
    fn mode_names_round_trip_and_reject_typos() {
        assert_eq!(Mode::from_name(" off "), Some(Mode::Off));
        assert_eq!(Mode::from_name("OBSERVE"), Some(Mode::Observe));
        assert_eq!(Mode::from_name(" Adaptive "), Some(Mode::Adaptive));
        // A typo is refused at the boundary, so no spelling silently enables a
        // mode that edits a request.
        assert_eq!(Mode::from_name("adaptve"), None);
        assert_eq!(Mode::from_name("on"), None);
        assert!(!Mode::Off.is_active());
        assert!(Mode::Observe.is_active());
        assert!(Mode::Adaptive.is_active());
        // Only one mode may act, and this is the single answer to that.
        assert!(!Mode::Off.applies());
        assert!(!Mode::Observe.applies());
        assert!(Mode::Adaptive.applies());
        assert_eq!(Mode::default(), Mode::Off);
    }

    #[test]
    fn an_off_pipeline_costs_nothing_and_records_nothing() {
        let pipeline = pipeline(Mode::Off);
        let mut request = request(ActionIntent::Action, None);
        assert!(
            pipeline
                .decide(&mut request, "test-agent", &facts())
                .is_none()
        );
        assert!(pipeline.audit().is_empty());
        assert_eq!(
            request.temperature, None,
            "an off pipeline leaves the request exactly as the host assembled it"
        );
    }

    #[test]
    fn the_shipped_facts_open_both_parameters() {
        // A pipeline a host never configures still runs a round an Observe
        // record can explain, instead of refusing everything for lack of an
        // allowance nobody set.
        let pipeline = GenerationPipeline::shipped();
        assert_eq!(pipeline.facts().allowed.len(), Param::ALL.len());
        assert_eq!(pipeline.facts().config_version, 0);
        pipeline.set_facts(RequestFacts {
            config_version: 7,
            ..facts()
        });
        assert_eq!(pipeline.facts().config_version, 7);
    }

    #[test]
    fn observe_records_the_change_it_would_make_without_making_it() {
        let pipeline = pipeline(Mode::Observe);
        let mut request = request(ActionIntent::Action, Some(0.9));
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts())
            .expect("observe mode must produce a decision");
        assert_eq!(decision.mode, Mode::Observe);
        assert!(!decision.applied);
        assert_eq!(decision.accepted.len(), 1);
        assert_eq!(decision.changes, vec![advice("0.9")]);
        // Observing does not touch the request: the mode cannot change a call.
        assert_eq!(request.temperature, Some(0.9));
        assert_eq!(pipeline.audit().len(), 1);
        assert_eq!(pipeline.audit().latest().map(|d| d.applied), Some(false));
    }

    #[test]
    fn adaptive_applies_exactly_the_advice_it_records() {
        let pipeline = pipeline(Mode::Adaptive);
        let mut request = request(ActionIntent::Action, Some(0.9));
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts())
            .expect("adaptive mode must produce a decision");
        assert_eq!(decision.mode, Mode::Adaptive);
        assert!(decision.applied);
        assert_eq!(request.temperature, Some(SHIPPED_ACTION_TEMPERATURE));
        assert_eq!(decision.changes, vec![advice("0.9")]);
        // The record is the request's difference, so an audit trail cannot
        // say the round changed something it did not.
        assert_eq!(
            decision.changes[0].to,
            format!("{}", request.temperature.expect("a written value"))
        );
        assert_eq!(pipeline.audit().latest().map(|d| d.applied), Some(true));
    }

    #[test]
    fn adaptive_leaves_a_parameter_it_has_no_advice_about_alone() {
        // The rule advises a sampling temperature. Reasoning effort is a
        // separate dimension, so an acting round must not touch it.
        let pipeline = pipeline(Mode::Adaptive);
        let mut request = LlmRequest {
            reasoning_effort: Some(ReasoningEffort::High),
            ..request(ActionIntent::Action, Some(0.9))
        };
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts())
            .expect("a decision");
        assert!(decision.applied);
        assert_eq!(request.reasoning_effort, Some(ReasoningEffort::High));
    }

    #[test]
    fn adaptive_never_overwrites_a_value_the_reader_set() {
        let pipeline = pipeline(Mode::Adaptive);
        let mut request = request(ActionIntent::Action, Some(0.9));
        let facts = RequestFacts {
            temperature_source: Some(ParamSource::UserExplicit),
            ..facts()
        };
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts)
            .expect("a decision");
        assert!(!decision.applied);
        assert_eq!(
            request.temperature,
            Some(0.9),
            "the reader's own value outranks any policy"
        );
        assert!(decision.changes.is_empty());
        assert_eq!(decision.rejected.len(), 1);
        assert_eq!(decision.rejected[0].rejection, Rejection::NotAllowed);
    }

    #[test]
    fn adaptive_fails_open_when_the_advice_is_out_of_bounds() {
        let pipeline = pipeline(Mode::Adaptive);
        pipeline.set_bounds(ValidationBounds {
            temperature_max: 0.1,
            ..ValidationBounds::default()
        });
        let mut request = request(ActionIntent::Action, Some(0.9));
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts())
            .expect("a decision");
        assert!(!decision.applied);
        assert_eq!(
            request.temperature,
            Some(0.9),
            "a refused value keeps the request's own value instead of a clamped one"
        );
        assert_eq!(decision.rejected[0].rejection, Rejection::OutOfRange);
    }

    #[test]
    fn adaptive_rewrites_nothing_when_the_request_already_sends_the_advice() {
        let pipeline = pipeline(Mode::Adaptive);
        let mut request = request(ActionIntent::Action, Some(SHIPPED_ACTION_TEMPERATURE));
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts())
            .expect("a decision");
        assert_eq!(decision.accepted.len(), 1);
        assert!(
            decision.changes.is_empty(),
            "{:?}",
            decision.changes
        );
        assert!(
            !decision.applied,
            "a no-op round must not report a change it did not make"
        );
    }

    #[test]
    fn the_decision_carries_the_request_id_it_shaped() {
        // The audit record is joined to the send by id; without it a diagnostic
        // cannot say which call a policy's advice belonged to.
        let pipeline = pipeline(Mode::Observe);
        let mut request = LlmRequest {
            request_id: Some("req-7".to_string()),
            ..request(ActionIntent::Action, Some(0.9))
        };
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts())
            .expect("a decision");
        assert_eq!(decision.request_id.as_deref(), Some("req-7"));
    }

    #[test]
    fn a_value_that_already_matches_is_accepted_but_not_a_change() {
        let pipeline = pipeline(Mode::Observe);
        let mut request = request(ActionIntent::Action, Some(SHIPPED_ACTION_TEMPERATURE));
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts())
            .expect("a decision");
        assert_eq!(decision.accepted.len(), 1);
        assert!(decision.changes.is_empty(), "{:?}", decision.changes);
    }

    #[test]
    fn a_reader_set_value_is_locked_and_never_advised_on() {
        let pipeline = pipeline(Mode::Observe);
        let mut request = request(ActionIntent::Action, Some(0.9));
        let facts = RequestFacts {
            temperature_source: Some(ParamSource::UserExplicit),
            ..facts()
        };
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts)
            .expect("a decision");
        assert!(decision.accepted.is_empty());
        assert!(decision.changes.is_empty());
        assert_eq!(decision.rejected.len(), 1);
        assert_eq!(decision.rejected[0].rejection, Rejection::NotAllowed);
    }

    #[test]
    fn an_unsent_parameter_is_not_settable_and_says_so() {
        // A parameter the request does not carry is one the host has never
        // proven the model accepts, so advice about it is refused with the
        // reason rather than sent as a guess.
        let observing = pipeline(Mode::Observe);
        let mut unsent = request(ActionIntent::Action, None);
        let decision = observing
            .decide(&mut unsent, "test-agent", &facts())
            .expect("a decision");
        assert!(decision.changes.is_empty());
        assert_eq!(decision.accepted.len(), 0);
        assert_eq!(decision.rejected[0].rejection, Rejection::CapabilityUnknown);
        // An acting round refuses it the same way, so a parameter nothing
        // declares support for can never be introduced by a policy.
        let acting = pipeline(Mode::Adaptive);
        let mut unsent = request(ActionIntent::Action, None);
        assert!(acting.decide(&mut unsent, "test-agent", &facts()).is_some());
        assert_eq!(unsent.temperature, None);
    }

    #[test]
    fn a_non_action_turn_advises_nothing() {
        let pipeline = pipeline(Mode::Observe);
        let mut request = request(ActionIntent::Explanation, Some(0.7));
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts())
            .expect("a decision");
        assert!(decision.accepted.is_empty());
        assert!(decision.changes.is_empty());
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
                changes: Vec::new(),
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
        let mut request = request(ActionIntent::Action, Some(0.9));
        let decision = pipeline
            .decide(&mut request, "test-agent", &facts())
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

