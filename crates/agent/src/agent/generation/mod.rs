//! Generation policy: who decides a request's sampling parameters (issue #466).
//!
//! Today the answer is "the host config, then the reader" - a constant
//! temperature and an optional effort string threaded through
//! [`crate::agent::AgentConfig`]. This module is the seam where a *policy* can
//! answer instead, without ever touching request assembly:
//!
//! | module | responsibility |
//! |---|---|
//! | [`context`] | the read-only inputs a policy may see (counts, enums, provenance) |
//! | [`proposal`] | a policy's advice: one whitelisted parameter, one tagged value |
//! | [`provider`] | the trait and the deterministic, `(priority, id)`-ordered snapshot |
//! | [`builtin`] | the shipped fixed rule ("an action turn samples cool") |
//! | [`coordinator`] | dispatch with panic/cost isolation, then first-wins merge |
//! | [`validator`] | final bounds/permission check; reject, never clamp |
//! | [`apply`] | mode, audit record and the only sanctioned write-back path |
//!
//! Phase 0+1 ships [`apply::Mode::Off`] (default) and [`apply::Mode::Observe`]:
//! the pipeline runs and records, and the request is not modified. Phase 2 adds
//! [`apply::Mode::Adaptive`], where the values validation accepted are written
//! back - and only those, so a rejected, clamped-away or reader-locked value can
//! never reach a model call. The mode is a workspace setting, so a host that
//! never asks for it pays nothing and shapes nothing.
//!
//! Two invariants hold across the whole module and are pinned by tests:
//!
//! - **The request is read-only.** Building a [`context::PolicyContext`] copies
//!   identifiers, numbers and enums; it never clones `input`, the tools or a
//!   message, so the cost does not grow with the conversation.
//! - **Advice is never coerced.** A value that is out of bounds, forbidden,
//!   unknown to the model, or filed under the wrong parameter is rejected with
//!   a reason, not clamped or rewritten.

pub mod apply;
pub mod builtin;
pub mod context;
pub mod coordinator;
pub mod proposal;
pub mod provider;
pub mod validator;

pub use apply::{Accepted, Audit, Change, Decision, GenerationPipeline, Mode, write_back};
pub use builtin::{FixedRulePolicy, SHIPPED_ACTION_TEMPERATURE};
pub use context::{
    Capability, ModelCapabilities, Param, ParamSource, PolicyContext, Reading, RequestFacts,
};
pub use coordinator::{
    Candidate, Delivered, FailureKind, Merge, PolicyCoordinator, PolicyFailure, PolicyRound,
};
pub use proposal::{PolicyProposal, ProposedValue, Suggestion};
pub use provider::{GenerationPolicyProvider, PolicySet};
pub use validator::{
    PolicyValidator, Rejected, Rejection, Validated, ValidatedMerge, ValidationBounds,
};
