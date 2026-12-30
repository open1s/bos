#![warn(missing_docs)]
//! The capability domain: identity, descriptors, the provider contract, and the
//! two-level composition resolver.

pub mod artifact;
pub mod assembly;
pub mod catalogue;
pub mod composition;
pub mod context;
pub mod descriptor;
pub mod error;
pub mod events;
pub mod id;
pub mod jobs;
pub mod lock;
pub mod proposal;
pub mod provider;
pub mod snapshot;
pub mod transport;
pub mod workspace;

pub use artifact::{
    ArtifactCustody, ArtifactDigest, ArtifactDownload, ArtifactError, ArtifactId,
    ArtifactProvenance, ArtifactQuotas, ArtifactRef, ArtifactService, ArtifactUpload,
    ArtifactUploadMeta, DigestAlgorithm, MAX_ARTIFACT_TRANSFER_CHUNK, detect_media_type,
    validate_media_type,
};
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
    SideEffect, Visibility, validate_descriptor,
};
pub use error::{CapabilityError, DeliveryState};
pub use events::{
    EventError, EventLimits, EventRecord, EventSink, InvocationEvent, error_code,
    terminal_event_for_error,
};
pub use id::{
    CapabilityId, CapabilityKind, InvalidId, NodeId, ProviderId, SurfaceName, VersionSource,
    WorkspaceId,
};
pub use jobs::{JobFailure, JobId, JobLimits, JobManager, JobResult, JobState, JobStatus};
pub use provider::{
    CapabilityCall, CapabilityContent, CapabilityOutput, CapabilityProvider, ProviderHealth,
    ProviderKind, Usage,
};
pub use snapshot::{CapabilitySnapshot, CompositionSnapshot, SnapshotOrigin};
pub use transport::{FederationMessage, FederationTransport, MessageId, PeerSession, unix_ms};
pub use workspace::{
    WorkspaceError, WorkspaceLifecycle, WorkspaceRuntime, WorkspaceState, remote_provider_id,
};
