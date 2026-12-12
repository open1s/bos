//! Policy providers and the immutable set the coordinator dispatches over
//! (issue #466).

use std::sync::Arc;

use super::context::PolicyContext;
use super::proposal::PolicyProposal;

/// One generation-policy implementation.
pub trait GenerationPolicyProvider: Send + Sync {
    /// The policy's stable id; it is the audit identity and the tie-breaker in
    /// the merge order.
    fn id(&self) -> &str;

    /// The implementation version, so a recorded decision can be reproduced.
    fn version(&self) -> u32;

    /// The priority this policy claims. Higher wins a conflict.
    fn priority(&self) -> u16;

    /// Propose for one request. Must be pure, cheap and panic-free; a panic is
    /// isolated by the coordinator but still costs the round its budget.
    fn propose(&self, context: &PolicyContext) -> PolicyProposal;
}

/// An immutable, deterministically ordered snapshot of the active policies.
#[derive(Clone, Default)]
pub struct PolicySet {
    policies: Vec<Arc<dyn GenerationPolicyProvider>>,
}

impl PolicySet {
    /// Build the snapshot, ordering it deterministically.
    pub fn new(mut policies: Vec<Arc<dyn GenerationPolicyProvider>>) -> Self {
        policies.sort_by(|a, b| {
            b.priority()
                .cmp(&a.priority())
                .then_with(|| a.id().cmp(b.id()))
        });
        let mut seen: Vec<String> = Vec::with_capacity(policies.len());
        policies.retain(|policy| {
            let id = policy.id().to_string();
            if seen.iter().any(|known| known == &id) {
                false
            } else {
                seen.push(id);
                true
            }
        });
        Self { policies }
    }

    /// A set with no policies: the coordinator still runs (and records an
    /// empty round), which is what makes Observe possible before any policy
    /// is registered.
    pub fn empty() -> Self {
        Self {
            policies: Vec::new(),
        }
    }

    /// The policies in dispatch order.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn GenerationPolicyProvider>> {
        self.policies.iter()
    }

    /// How many policies this snapshot holds.
    pub fn len(&self) -> usize {
        self.policies.len()
    }

    /// Whether no policy is registered.
    pub fn is_empty(&self) -> bool {
        self.policies.is_empty()
    }
}

impl std::fmt::Debug for PolicySet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<(&str, u16)> = self
            .policies
            .iter()
            .map(|policy| (policy.id(), policy.priority()))
            .collect();
        f.debug_struct("PolicySet").field("policies", &ids).finish()
    }
}
