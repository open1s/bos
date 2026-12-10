//! The shipped builtin policy (issue #466, Phase 1).
//!
//! One fixed rule, no learning, no hidden state and no clock: given the same
//! context it returns the same proposal. Its job in this phase is to make the
//! pipeline observable end to end - Observe records exactly what it *would*
//! have changed - rather than to be clever. A learned or task-driven policy is
//! explicitly out of scope for issue #466.

use react::llm::ActionIntent;

use super::context::{Param, PolicyContext};
use super::proposal::{PolicyProposal, ProposedValue, Suggestion};
use super::provider::GenerationPolicyProvider;

/// The temperature a change-making turn samples at, absent a reader choice.
///
/// BSH resolves the same number as its coding default
/// (`bsh::settings::CODING_TEMPERATURE`); the host passes it in so this crate
/// does not have to know the shell's policy.
pub const SHIPPED_ACTION_TEMPERATURE: f32 = 0.2;

/// A turn that makes a change wants low-variance sampling; a turn that explains
/// or chats keeps whatever the reader and the host already chose.
///
/// The rule reads only the classified intent, so it cannot be influenced by
/// request content, and it advises one parameter only: a temperature rule says
/// nothing about reasoning effort, which is a separate dimension.
#[derive(Debug, Clone, Copy)]
pub struct FixedRulePolicy {
    action_temperature: f32,
}

impl Default for FixedRulePolicy {
    fn default() -> Self {
        Self {
            action_temperature: SHIPPED_ACTION_TEMPERATURE,
        }
    }
}

impl FixedRulePolicy {
    /// The same rule with a host-chosen sampling temperature for action turns.
    pub fn new(action_temperature: f32) -> Self {
        Self { action_temperature }
    }

    /// The policy id, for callers that name it in configuration or tests.
    pub const ID: &'static str = "builtin.fixed-rule";
}

impl GenerationPolicyProvider for FixedRulePolicy {
    fn id(&self) -> &str {
        Self::ID
    }

    fn version(&self) -> u32 {
        1
    }

    /// Below every policy a host might add, so a more specific one can win a
    /// conflict without renumbering this one.
    fn priority(&self) -> u16 {
        100
    }

    fn propose(&self, context: &PolicyContext) -> PolicyProposal {
        if context.intent != ActionIntent::Action || !context.allows(Param::Temperature) {
            return PolicyProposal::no_opinion();
        }
        PolicyProposal::suggests(
            "action-turn-sampling",
            vec![Suggestion::new(
                Param::Temperature,
                ProposedValue::Temperature(self.action_temperature),
                "action-turn-coding-temperature",
            )],
        )
        .with_confidence(0.5)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use react::llm::{ActionIntent, ApiMode, LlmRequest};

    use super::*;
    use crate::agent::generation::context::{Reading, RequestFacts};

    fn context(intent: ActionIntent, allowed: BTreeSet<Param>) -> PolicyContext {
        let request = LlmRequest {
            model: "test-model".to_string(),
            temperature: Some(0.7),
            intent,
            ..Default::default()
        };
        PolicyContext::read(
            &request,
            "test-agent",
            &RequestFacts {
                allowed,
                ..Default::default()
            },
        )
    }

    #[test]
    fn an_action_turn_advises_the_coding_temperature() {
        let allowed = Param::ALL.iter().copied().collect();
        let proposal = FixedRulePolicy::default().propose(&context(ActionIntent::Action, allowed));
        assert!(!proposal.is_no_opinion());
        assert_eq!(proposal.suggestions.len(), 1);
        assert_eq!(proposal.suggestions[0].param, Param::Temperature);
        assert_eq!(
            proposal.suggestions[0].value,
            ProposedValue::Temperature(SHIPPED_ACTION_TEMPERATURE)
        );
        // The rule says nothing about reasoning effort: the two parameters are
        // decided independently.
        assert!(
            proposal
                .suggestions
                .iter()
                .all(|suggestion| suggestion.param != Param::ReasoningEffort)
        );
    }

    #[test]
    fn a_turn_that_is_not_a_change_gets_no_opinion() {
        let allowed: std::collections::BTreeSet<Param> = Param::ALL.iter().copied().collect();
        for intent in [ActionIntent::Explanation, ActionIntent::Unknown] {
            let proposal = FixedRulePolicy::default().propose(&context(intent, allowed.clone()));
            assert!(proposal.is_no_opinion(), "{intent:?} must draw no advice");
        }
    }

    #[test]
    fn a_parameter_the_round_does_not_allow_is_not_advised_on() {
        let proposal = FixedRulePolicy::default().propose(&context(
            ActionIntent::Action,
            [Param::ReasoningEffort].into_iter().collect(),
        ));
        assert!(proposal.is_no_opinion());
    }

    #[test]
    fn the_context_reads_the_request_without_touching_its_content() {
        let request = LlmRequest {
            model: "test-model".to_string(),
            temperature: Some(0.4),
            api_mode: ApiMode::Responses,
            intent: ActionIntent::Action,
            ..Default::default()
        };
        let facts = RequestFacts {
            temperature_source: Some(crate::agent::generation::context::ParamSource::UserExplicit),
            history_messages: 12,
            config_version: 7,
            ..Default::default()
        };
        let context = PolicyContext::read(&request, "test-agent", &facts);
        assert_eq!(
            context.temperature,
            Reading::new(
                Some(0.4),
                crate::agent::generation::context::ParamSource::UserExplicit
            )
        );
        assert_eq!(context.reasoning_effort.source.as_str(), "model-default");
        assert_eq!(context.history_messages, 12);
        assert_eq!(context.config_version, 7);
        assert_eq!(context.api_mode, ApiMode::Responses);
        assert_eq!(context.offered_tools, 0);
    }
}
