#![warn(missing_docs)]
//! The capability domain: identity, descriptors, the provider contract, and the
//! two-level composition resolver.

pub mod assembly;
pub mod catalogue;
pub mod composition;
pub mod context;
pub mod descriptor;
pub mod error;
pub mod id;
pub mod lock;
pub mod proposal;
pub mod provider;
pub mod snapshot;
pub mod transport;
pub mod workspace;

pub use catalogue::Catalogue;
pub use composition::{
    Binding, CapabilityRequirement, CompositionError, CompositionId, CompositionSpec, GrantRef,
    LocalScope, PeerCatalogue, PeerRef, RemotePolicy, ResolvedCapability, ResolvedComposition,
    resolve_host,
};
pub use context::{
    CancelToken, CompositionRef, DelegationHop, InvocationContext, InvocationId, PolicyDecisionRef,
    Principal, TaskId, TraceContext, TurnId,
};
pub use descriptor::{
    CapabilityDescriptor, FeatureSet, InvocationLimits, OutputContract, Permission, Risk,
    SideEffect, Visibility,
};
pub use error::{CapabilityError, DeliveryState};
pub use id::{
    CapabilityId, CapabilityKind, InvalidId, NodeId, ProviderId, SurfaceName, VersionSource,
    WorkspaceId,
};
pub use provider::{
    CapabilityCall, CapabilityContent, CapabilityOutput, CapabilityProvider, ProviderHealth,
    ProviderKind, Usage,
};
pub use snapshot::{CapabilitySnapshot, CompositionSnapshot, SnapshotOrigin};
pub use transport::{FederationMessage, FederationTransport, MessageId, PeerSession, unix_ms};
pub use workspace::{
    WorkspaceError, WorkspaceLifecycle, WorkspaceRuntime, WorkspaceState, remote_provider_id,
};
