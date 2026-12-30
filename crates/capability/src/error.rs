//! The capability error taxonomy.

use crate::context::PolicyDecisionRef;
use crate::id::CapabilityId;
use serde::{Deserialize, Serialize};

/// Whether a message left this Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// The message never left this Node.
    NotSent,
    /// The message left this Node; no answer was received.
    Sent,
}

/// One classified capability failure.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CapabilityError {
    /// The request contradicted the declared contract.
    #[error("invalid capability request: {message}")]
    Invalid {
        /// What was wrong.
        message: String,
    },
    /// A policy refused the call.
    #[error("capability denied: {reason}")]
    Denied {
        /// Why it was refused.
        reason: String,
        /// The decision that refused it, when the kernel records one.
        policy: Option<PolicyDecisionRef>,
    },
    /// The capability does not exist, or was revoked.
    #[error("capability not found: {capability}")]
    NotFound {
        /// The capability that was asked for.
        capability: CapabilityId,
    },
    /// A delegated task does not exist, or was never created.
    #[error("delegation not found: {delegation}")]
    DelegationNotFound {
        /// The delegation that was asked for.
        delegation: String,
    },
    /// The provider cannot serve it right now.
    #[error("capability unavailable: {reason}")]
    Unavailable {
        /// Why it is unavailable.
        reason: String,
    },
    /// The peer's discovery record is not current enough to trust.
    #[error("discovery record not current: {reason}")]
    StaleDiscovery {
        /// Which freshness rule failed.
        reason: String,
    },
    /// This message was already accepted from the same sender.
    #[error("duplicate message: {message}")]
    Duplicate {
        /// Which message was a duplicate.
        message: String,
    },
    /// A quota or rate limit refused it.
    #[error("capability rate limited")]
    RateLimited {
        /// How long the caller should wait, when the provider says.
        retry_after_ms: Option<u64>,
    },
    /// The deadline expired before the call finished.
    #[error("capability timed out after {elapsed_ms} ms")]
    Timeout {
        /// How long the call ran.
        elapsed_ms: u64,
        /// Whatever was produced before the deadline.
        partial: Option<serde_json::Value>,
    },
    /// A host resource limit refused the call.
    #[error("capability resource limit: {message}")]
    ResourceLimit {
        /// Which limit was hit.
        message: String,
    },
    /// A long-running job has not reached a terminal state yet.
    #[error("job {job} is not ready ({state})")]
    JobNotReady {
        /// The job identity.
        job: String,
        /// Its current state.
        state: String,
    },
    /// The call was cancelled.
    #[error("capability cancelled")]
    Cancelled,
    /// The provider ran and failed.
    #[error("capability provider failed: {message}")]
    ProviderFailed {
        /// The provider's account of the failure.
        message: String,
    },
    /// The transport failed.
    #[error("capability transport failed ({delivered:?}): {message}")]
    Transport {
        /// The transport's account of the failure.
        message: String,
        /// Whether the message left this Node.
        delivered: DeliveryState,
    },
    /// The request was delivered and its outcome is unknown.
    #[error("capability outcome unknown: {message}")]
    UnknownOutcome {
        /// What is known about the failure.
        message: String,
    },
}
