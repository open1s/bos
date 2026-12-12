//! Generation policy: who decides a request's sampling parameters (issue #466).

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
