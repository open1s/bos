//! Deterministic dispatch and merge of policy advice (issue #466).
//!
//! The coordinator iterates the immutable [`PolicySet`] snapshot in its own
//! order, isolates failures, and merges per parameter with "first in dispatch
//! order wins". Because the set is ordered by `(priority desc, id asc)` at
//! build time, the outcome cannot depend on registration order, hash iteration
//! or thread scheduling, and the same policies always produce the same merge.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::context::{Param, PolicyContext};
use super::proposal::{PolicyProposal, ProposedValue, Suggestion};
use super::provider::PolicySet;

/// How one policy run failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The policy panicked; the panic was caught and contained.
    Panicked,
    /// The policy exceeded the per-policy CPU budget, so its advice was dropped
    /// rather than allowed to stretch the request's latency.
    OverBudget,
}

impl FailureKind {
    /// The stable audit name.
    pub fn as_str(&self) -> &'static str {
        match self {
            FailureKind::Panicked => "panicked",
            FailureKind::OverBudget => "over-budget",
        }
    }
}

/// A policy that could not contribute to this round.
#[derive(Debug, Clone)]
pub struct PolicyFailure {
    /// The policy's id.
    pub policy: String,
    /// Why it was dropped.
    pub kind: FailureKind,
    /// How long it had run when it was dropped.
    pub elapsed: Duration,
}

/// One policy's contribution, stamped with the identity it dispatched under.
#[derive(Debug, Clone)]
pub struct Delivered {
    /// The policy's id.
    pub policy: String,
    /// The policy's version.
    pub version: u32,
    /// The priority the dispatch order used.
    pub priority: u16,
    /// The policy's own confidence, when it expressed one.
    pub confidence: Option<f32>,
    /// The proposal's explanation code.
    pub explanation: &'static str,
    /// What it advised (empty for a no-opinion proposal).
    pub suggestions: Vec<Suggestion>,
    /// How long the policy took.
    pub elapsed: Duration,
}

/// One parameter's winning suggestion.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The value being advised.
    pub value: ProposedValue,
    /// The policy that advised it.
    pub policy: String,
    /// The priority that won.
    pub priority: u16,
    /// The suggestion's explanation code.
    pub explanation: &'static str,
}

/// The merge result: one candidate per parameter, decided independently.
#[derive(Debug, Clone, Default)]
pub struct Merge {
    /// The winning temperature suggestion.
    pub temperature: Option<Candidate>,
    /// The winning reasoning-effort suggestion.
    pub reasoning_effort: Option<Candidate>,
}

impl Merge {
    /// The candidate for `param`.
    pub fn of(&self, param: Param) -> Option<&Candidate> {
        match param {
            Param::Temperature => self.temperature.as_ref(),
            Param::ReasoningEffort => self.reasoning_effort.as_ref(),
        }
    }

    /// Offer a suggestion; the first offer for a parameter wins.
    ///
    /// Suggestions are keyed by the parameter they *name*, never by the value
    /// they carry: a mismatched pair reaches the validator, which rejects it
    /// with a reason, instead of silently rewriting the policy's intent.
    fn offer(&mut self, suggestion: &Suggestion, policy: &str, priority: u16) {
        let slot = match suggestion.param {
            Param::Temperature => &mut self.temperature,
            Param::ReasoningEffort => &mut self.reasoning_effort,
        };
        if slot.is_some() {
            return;
        }
        *slot = Some(Candidate {
            value: suggestion.value,
            policy: policy.to_string(),
            priority,
            explanation: suggestion.explanation,
        });
    }
}

/// Everything one round produced.
#[derive(Debug, Clone, Default)]
pub struct PolicyRound {
    /// What each policy said, in dispatch order (no-opinions included).
    pub proposals: Vec<Delivered>,
    /// The policies that were dropped.
    pub failures: Vec<PolicyFailure>,
    /// The merged advice, one winner per parameter.
    pub merged: Merge,
    /// The whole round's cost.
    pub elapsed: Duration,
}

/// Dispatches the policy snapshot and merges its advice.
pub struct PolicyCoordinator {
    policies: Arc<PolicySet>,
    budget: Duration,
}

impl PolicyCoordinator {
    /// A coordinator over one immutable snapshot, with a per-policy CPU budget.
    pub fn new(policies: Arc<PolicySet>, budget: Duration) -> Self {
        Self { policies, budget }
    }

    /// The snapshot this coordinator dispatches over.
    pub fn policies(&self) -> &Arc<PolicySet> {
        &self.policies
    }

    /// The per-policy budget.
    pub fn budget(&self) -> Duration {
        self.budget
    }

    /// Run every policy once and merge the advice.
    ///
    /// A panic or an over-budget policy is recorded and dropped; the round
    /// continues, and the request keeps its own values for that parameter. The
    /// budget is checked after the call because synchronous CPU code cannot be
    /// preempted here - a policy that keeps exceeding it has to be turned off,
    /// which the failure record makes visible.
    pub fn round(&self, context: &PolicyContext) -> PolicyRound {
        let started = Instant::now();
        let mut round = PolicyRound::default();
        for policy in self.policies.iter() {
            let began = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| policy.propose(context)));
            let elapsed = began.elapsed();
            let proposal: PolicyProposal = match outcome {
                Ok(proposal) => proposal,
                Err(_) => {
                    round.failures.push(PolicyFailure {
                        policy: policy.id().to_string(),
                        kind: FailureKind::Panicked,
                        elapsed,
                    });
                    continue;
                }
            };
            if elapsed > self.budget {
                round.failures.push(PolicyFailure {
                    policy: policy.id().to_string(),
                    kind: FailureKind::OverBudget,
                    elapsed,
                });
                continue;
            }
            let priority = policy.priority();
            for suggestion in &proposal.suggestions {
                round.merged.offer(suggestion, policy.id(), priority);
            }
            round.proposals.push(Delivered {
                policy: policy.id().to_string(),
                version: policy.version(),
                priority,
                confidence: proposal.confidence,
                explanation: proposal.explanation,
                suggestions: proposal.suggestions,
                elapsed,
            });
        }
        round.elapsed = started.elapsed();
        round
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use react::llm::ReasoningEffort;

    use super::*;
    use crate::agent::generation::context::{Param, PolicyContext, RequestFacts};
    use crate::agent::generation::proposal::PolicyProposal;
    use crate::agent::generation::provider::GenerationPolicyProvider;

    struct TestPolicy {
        id: &'static str,
        priority: u16,
        answer: fn() -> PolicyProposal,
    }

    impl GenerationPolicyProvider for TestPolicy {
        fn id(&self) -> &str {
            self.id
        }
        fn version(&self) -> u32 {
            1
        }
        fn priority(&self) -> u16 {
            self.priority
        }
        fn propose(&self, _context: &PolicyContext) -> PolicyProposal {
            (self.answer)()
        }
    }

    fn temperature(value: f32) -> PolicyProposal {
        PolicyProposal::suggests(
            "test",
            vec![Suggestion::new(
                Param::Temperature,
                ProposedValue::Temperature(value),
                "test",
            )],
        )
    }

    fn effort(value: ReasoningEffort) -> PolicyProposal {
        PolicyProposal::suggests(
            "test",
            vec![Suggestion::new(
                Param::ReasoningEffort,
                ProposedValue::ReasoningEffort(value),
                "test",
            )],
        )
    }

    fn policy(
        id: &'static str,
        priority: u16,
        answer: fn() -> PolicyProposal,
    ) -> Arc<dyn GenerationPolicyProvider> {
        Arc::new(TestPolicy {
            id,
            priority,
            answer,
        })
    }

    fn context() -> PolicyContext {
        let request = react::llm::LlmRequest::default();
        PolicyContext::read(
            &request,
            "test",
            &RequestFacts {
                allowed: Param::ALL.into_iter().collect(),
                ..Default::default()
            },
        )
    }

    fn coordinator(
        policies: Vec<Arc<dyn GenerationPolicyProvider>>,
        budget: Duration,
    ) -> PolicyCoordinator {
        PolicyCoordinator::new(Arc::new(PolicySet::new(policies)), budget)
    }

    fn generous() -> Duration {
        Duration::from_millis(50)
    }

    #[test]
    fn order_does_not_change_the_merge() {
        let forward = coordinator(
            vec![
                policy("a", 10, || temperature(0.1)),
                policy("b", 10, || temperature(0.9)),
            ],
            generous(),
        );
        let backward = coordinator(
            vec![
                policy("b", 10, || temperature(0.9)),
                policy("a", 10, || temperature(0.1)),
            ],
            generous(),
        );
        let first = forward.round(&context());
        let second = backward.round(&context());
        // Equal priority: the id decides, so both orders agree.
        assert_eq!(
            first.merged.temperature.as_ref().map(|c| c.policy.as_str()),
            Some("a")
        );
        assert_eq!(
            second
                .merged
                .temperature
                .as_ref()
                .map(|c| c.policy.as_str()),
            Some("a")
        );
    }

    #[test]
    fn a_higher_priority_policy_wins_regardless_of_registration_order() {
        for order in [[0usize, 1usize], [1, 0]] {
            let policies = [
                policy("low", 10, || temperature(0.1)),
                policy("high", 90, || temperature(0.9)),
            ];
            let set = coordinator(
                vec![policies[order[0]].clone(), policies[order[1]].clone()],
                generous(),
            );
            let round = set.round(&context());
            assert_eq!(
                round.merged.temperature.as_ref().map(|c| c.policy.as_str()),
                Some("high")
            );
        }
    }

    #[test]
    fn no_opinion_does_not_clear_a_value() {
        let round = coordinator(
            vec![
                policy("quiet", 90, PolicyProposal::no_opinion),
                policy("loud", 10, || temperature(0.1)),
            ],
            generous(),
        )
        .round(&context());
        assert!(round.proposals.iter().any(|p| p.policy == "quiet"));
        assert_eq!(
            round.merged.temperature.as_ref().map(|c| c.value),
            Some(ProposedValue::Temperature(0.1))
        );
        assert!(round.merged.reasoning_effort.is_none());
    }

    #[test]
    fn parameters_merge_independently() {
        let round = coordinator(
            vec![
                policy("sampler", 50, || temperature(0.3)),
                policy("reasoner", 50, || effort(ReasoningEffort::High)),
            ],
            generous(),
        )
        .round(&context());
        assert_eq!(
            round.merged.temperature.as_ref().map(|c| c.value),
            Some(ProposedValue::Temperature(0.3))
        );
        assert_eq!(
            round.merged.reasoning_effort.as_ref().map(|c| c.value),
            Some(ProposedValue::ReasoningEffort(ReasoningEffort::High))
        );
    }

    /// A panic inside a policy must not escape the round or cost the other
    /// policies their advice. The default hook prints to stderr, which a
    /// reader could mistake for a failing test, so it is silenced for the
    /// duration of this one under a lock.
    static PANIC_HOOK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_panicking_policy_is_isolated() {
        fn boom() -> PolicyProposal {
            panic!("policy blew up");
        }
        let _guard = PANIC_HOOK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let round = coordinator(
            vec![
                policy("boom", 90, boom),
                policy("calm", 10, || temperature(0.4)),
            ],
            generous(),
        )
        .round(&context());
        std::panic::set_hook(previous);

        assert_eq!(round.failures.len(), 1);
        assert_eq!(round.failures[0].policy, "boom");
        assert_eq!(round.failures[0].kind, FailureKind::Panicked);
        // Fail-open: the surviving policy's advice still merges.
        assert_eq!(
            round.merged.temperature.as_ref().map(|c| c.policy.as_str()),
            Some("calm")
        );
    }

    #[test]
    fn an_over_budget_policy_is_dropped() {
        fn slow() -> PolicyProposal {
            std::thread::sleep(Duration::from_millis(8));
            temperature(0.9)
        }
        let round = coordinator(
            vec![
                policy("slow", 90, slow),
                policy("fast", 10, || temperature(0.4)),
            ],
            Duration::from_millis(1),
        )
        .round(&context());
        assert_eq!(round.failures.len(), 1);
        assert_eq!(round.failures[0].policy, "slow");
        assert_eq!(round.failures[0].kind, FailureKind::OverBudget);
        assert_eq!(
            round.merged.temperature.as_ref().map(|c| c.policy.as_str()),
            Some("fast")
        );
    }

    #[test]
    fn a_duplicated_policy_id_counts_once() {
        let set = PolicySet::new(vec![
            policy("same", 10, || temperature(0.1)),
            policy("same", 10, || temperature(0.9)),
        ]);
        assert_eq!(set.len(), 1);
    }

    /// The audit is the whole story: every policy appears exactly once, either
    /// as a proposal or as a failure, and each carries its own cost.
    #[test]
    fn every_policy_is_accounted_for_exactly_once() {
        fn boom() -> PolicyProposal {
            panic!("policy blew up");
        }
        let _guard = PANIC_HOOK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let round = coordinator(
            vec![
                policy("a", 30, || temperature(0.1)),
                policy("b", 20, boom),
                policy("c", 10, PolicyProposal::no_opinion),
            ],
            generous(),
        )
        .round(&context());
        std::panic::set_hook(previous);

        let mut seen: Vec<&str> = round
            .proposals
            .iter()
            .map(|p| p.policy.as_str())
            .chain(round.failures.iter().map(|f| f.policy.as_str()))
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, vec!["a", "b", "c"]);
        // Dispatch order is the snapshot's order, so `a` precedes `c`.
        assert_eq!(round.proposals[0].policy, "a");
        assert_eq!(round.proposals[1].policy, "c");
        assert!(round.elapsed >= round.proposals[0].elapsed);
    }
}
