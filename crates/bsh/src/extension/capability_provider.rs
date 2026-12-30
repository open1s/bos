//! BSH Ferris capability adapter: generation-owned providers lowered into the
//! shared `capability::CapabilityProvider` contract.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use agent::capability::descriptor::validate_descriptor;
use agent::capability::events::{EventError, EventSink, InvocationEvent};
use agent::capability::provider::{
    CapabilityCall, CapabilityContent, CapabilityOutput, CapabilityProvider, ProviderHealth,
    ProviderKind,
};
use agent::capability::{
    ArtifactService, CapabilityDescriptor, CapabilityError, CapabilityId, InvocationContext,
    InvocationId, Principal, ProviderId,
};
use ferris_sdk::ContributionOwner;
use ferris_sdk::capability_provider::ProviderDescriptor;
use ferris_sdk::host_runtime::Runtime;
use ferris_sdk::host_runtime::contract::{
    CapabilityEventObserver, CapabilityRuntimeCall, CapabilityRuntimeContext,
};
use ferris_sdk::types::{ExtensionError, ExtensionId, TrustLevel};

/// One capability provider contribution validated from the manifest and its
/// descriptor document, before generation ownership is applied.
#[derive(Clone)]
pub(crate) struct ContributedCapabilityProvider {
    pub(crate) contribution_id: String,
    pub(crate) handler: String,
    pub(crate) display_name: String,
    pub(crate) description: String,
    pub(crate) descriptors: Vec<CapabilityDescriptor>,
}

impl std::fmt::Debug for ContributedCapabilityProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContributedCapabilityProvider")
            .field("contribution_id", &self.contribution_id)
            .field("handler", &self.handler)
            .field("capabilities", &self.descriptors.len())
            .finish()
    }
}

/// Read and validate every declared `capability-provider` contribution for one
/// package. No extension code runs here.
pub(crate) fn load_capability_providers(
    manifest: &ferris_sdk::core_manifest::Manifest,
    root: &Path,
) -> Result<Vec<ContributedCapabilityProvider>, String> {
    let mut declared_capabilities = BTreeSet::new();
    for capability in manifest
        .capabilities
        .required
        .iter()
        .chain(manifest.capabilities.optional.iter())
    {
        declared_capabilities.insert(*capability);
    }
    let mut providers = Vec::with_capacity(manifest.contributes.capability_providers.len());
    let mut seen_providers = BTreeSet::new();
    for contribution in &manifest.contributes.capability_providers {
        if !seen_providers.insert(contribution.id.as_str().to_string()) {
            return Err(format!("duplicate capability provider {}", contribution.id));
        }
        let relative = contribution.descriptor_path()?;
        let path = root.join(&relative);
        let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        match std::fs::canonicalize(&path) {
            Ok(canonical) if !canonical.starts_with(&canonical_root) => {
                return Err(format!(
                    "capability provider {}: {} escapes the package root",
                    contribution.id,
                    relative.display()
                ));
            }
            _ => {}
        }
        let raw = std::fs::read_to_string(&path).map_err(|error| {
            format!(
                "capability provider {}: {} cannot be read: {error}",
                contribution.id,
                relative.display()
            )
        })?;
        let descriptor = ProviderDescriptor::parse(&raw).map_err(|error| {
            format!(
                "capability provider {}: {} is invalid: {error}",
                contribution.id,
                relative.display()
            )
        })?;
        descriptor
            .validate_for_contribution(contribution.id.as_str())
            .map_err(|error| format!("capability provider {}: {error}", contribution.id))?;
        for capability in &descriptor.capabilities {
            validate_descriptor(capability)
                .map_err(|error| format!("capability provider {}: {error}", contribution.id))?;
            for permission in &capability.permissions {
                let base = permission
                    .as_str()
                    .split(':')
                    .next()
                    .unwrap_or(permission.as_str());
                let parsed = base.parse::<ferris_sdk::capability::Capability>().map_err(|error| {
                    format!(
                        "capability {} permission {:?} is not in the capability catalogue: {error}",
                        capability.id, permission
                    )
                })?;
                if !declared_capabilities.contains(&parsed) {
                    return Err(format!(
                        "capability {} permission {:?} broadens the manifest capabilities",
                        capability.id, permission
                    ));
                }
            }
        }
        providers.push(ContributedCapabilityProvider {
            contribution_id: contribution.id.as_str().to_string(),
            handler: contribution.handler.clone(),
            display_name: descriptor.display_name.clone(),
            description: descriptor.description.clone(),
            descriptors: descriptor.capabilities,
        });
    }
    Ok(providers)
}

/// Runtime handshake: the active runtime must expose each declared handler with
/// exactly the descriptors published in the package. Any schema, permission,
/// identity or feature difference fails activation before publication.
pub(crate) async fn validate_provider_handshake(
    runtime: &Arc<dyn Runtime>,
    providers: &[ContributedCapabilityProvider],
) -> Result<(), String> {
    for provider in providers {
        let values = runtime
            .describe_capability_handler(&provider.handler)
            .await
            .map_err(|error| {
                format!(
                    "capability provider {} handler {:?} handshake failed: {error}",
                    provider.contribution_id, provider.handler
                )
            })?;
        let mut runtime_descriptors = Vec::with_capacity(values.len());
        for value in values {
            let descriptor: CapabilityDescriptor =
                serde_json::from_value(value).map_err(|error| {
                    format!(
                        "capability provider {}: runtime descriptor is not a capability descriptor: {error}",
                        provider.contribution_id
                    )
                })?;
            validate_descriptor(&descriptor).map_err(|error| {
                format!(
                    "capability provider {}: runtime descriptor is invalid: {error}",
                    provider.contribution_id
                )
            })?;
            runtime_descriptors.push(descriptor);
        }
        let mut declared = provider.descriptors.clone();
        runtime_descriptors.sort_by(|left, right| {
            (left.id.to_string(), left.surface.as_str())
                .cmp(&(right.id.to_string(), right.surface.as_str()))
        });
        declared.sort_by(|left, right| {
            (left.id.to_string(), left.surface.as_str())
                .cmp(&(right.id.to_string(), right.surface.as_str()))
        });
        if runtime_descriptors != declared {
            return Err(format!(
                "capability provider {} handler {:?}: runtime descriptors do not match the declared descriptor document",
                provider.contribution_id, provider.handler
            ));
        }
    }
    Ok(())
}

/// Build every generation-owned provider adapter for one candidate.
pub(crate) fn build_providers(
    generation: ferris_sdk::Generation,
    contributed: &[ContributedCapabilityProvider],
    runtime: Arc<dyn Runtime>,
    extension: &ExtensionId,
    workspace: Option<&Path>,
    trust: TrustLevel,
) -> Vec<Arc<FerrisCapabilityProvider>> {
    let instance = ferris_sdk::ExtensionInstanceId::new(format!(
        "workspace:{}:extension:{}",
        workspace
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "-".to_string()),
        extension.as_str()
    ));
    let owner = ContributionOwner::new(instance, generation.id());
    let artifacts = runtime.artifact_service().unwrap_or_default();
    contributed
        .iter()
        .map(|provider| {
            let provider_id = ProviderId::new(format!(
                "ferris:{}:{}",
                extension.as_str(),
                provider.contribution_id
            ));
            let descriptors: Vec<CapabilityDescriptor> = provider
                .descriptors
                .iter()
                .map(|descriptor| {
                    let mut rewritten = descriptor.clone();
                    rewritten.id =
                        CapabilityId::new(provider_id.clone(), descriptor.id.name.clone())
                            .expect("validated capability name");
                    rewritten
                })
                .collect();
            Arc::new(FerrisCapabilityProvider {
                provider_id,
                owner: owner.clone(),
                generation: generation.clone(),
                runtime: Arc::clone(&runtime),
                contribution_id: provider.contribution_id.clone(),
                handler: provider.handler.clone(),
                display_name: provider.display_name.clone(),
                description: provider.description.clone(),
                descriptors: descriptors.into(),
                active_calls: Mutex::new(BTreeMap::new()),
                artifacts: artifacts.clone(),
                trust,
                workspace: workspace.map(Path::to_path_buf),
            })
        })
        .collect()
}

struct ActiveCallGuard<'a> {
    provider: &'a FerrisCapabilityProvider,
    invocation: InvocationId,
}

impl Drop for ActiveCallGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.provider.active_calls.lock() {
            active.remove(&self.invocation);
        }
    }
}

/// Bridge runtime events into the bounded host event sink.
struct AdapterObserver {
    sink: EventSink,
    invocation_id: String,
    failure: Mutex<Option<CapabilityError>>,
}

impl AdapterObserver {
    fn new(sink: EventSink, invocation_id: String) -> Self {
        Self {
            sink,
            invocation_id,
            failure: Mutex::new(None),
        }
    }

    fn record_failure(&self, error: CapabilityError) {
        if let Ok(mut failure) = self.failure.lock()
            && failure.is_none()
        {
            *failure = Some(error);
        }
    }

    fn take_failure(&self) -> Option<CapabilityError> {
        self.failure
            .lock()
            .ok()
            .and_then(|mut failure| failure.take())
    }
}

impl CapabilityEventObserver for AdapterObserver {
    fn observe(&self, invocation_id: &str, _sequence: u64, event: serde_json::Value) {
        if invocation_id != self.invocation_id {
            self.record_failure(CapabilityError::ProviderFailed {
                message: format!(
                    "provider emitted an event for invocation {invocation_id:?}, not {:?}",
                    self.invocation_id
                ),
            });
            return;
        }
        let parsed: InvocationEvent = match serde_json::from_value(event) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.record_failure(CapabilityError::ProviderFailed {
                    message: format!("malformed capability event: {error}"),
                });
                return;
            }
        };
        if let Err(error) = self.sink.emit(parsed) {
            self.record_failure(event_error_to_capability(error));
        }
    }
}

/// A generation-owned capability provider backed by one Ferris runtime handler.
pub(crate) struct FerrisCapabilityProvider {
    provider_id: ProviderId,
    owner: ContributionOwner,
    generation: ferris_sdk::Generation,
    runtime: Arc<dyn Runtime>,
    contribution_id: String,
    handler: String,
    display_name: String,
    description: String,
    descriptors: Arc<[CapabilityDescriptor]>,
    active_calls: Mutex<BTreeMap<InvocationId, bool>>,
    artifacts: ArtifactService,
    trust: TrustLevel,
    workspace: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for FerrisCapabilityProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FerrisCapabilityProvider")
            .field("provider_id", &self.provider_id)
            .field("owner", &self.owner)
            .field("handler", &self.handler)
            .field("capabilities", &self.descriptors.len())
            .finish()
    }
}

impl FerrisCapabilityProvider {
    /// The exact owner token.
    pub(crate) fn owner(&self) -> &ContributionOwner {
        &self.owner
    }

    /// The provider identity scoped by this extension's provider contribution.
    pub(crate) fn id(&self) -> &ProviderId {
        &self.provider_id
    }

    /// The provider contribution id inside its extension.
    pub(crate) fn contribution_id(&self) -> &str {
        &self.contribution_id
    }

    /// The handler id the runtime exposes.
    pub(crate) fn handler(&self) -> &str {
        &self.handler
    }

    /// The generation id this provider belongs to.
    pub(crate) fn generation_id(&self) -> ferris_sdk::GenerationId {
        self.generation.id()
    }

    /// The validated descriptors this generation owns.
    pub(crate) fn descriptors(&self) -> &[CapabilityDescriptor] {
        &self.descriptors
    }

    /// The provider's display name.
    pub(crate) fn display_name(&self) -> &str {
        &self.display_name
    }

    /// The provider's description.
    pub(crate) fn description(&self) -> &str {
        &self.description
    }

    /// The shared artifact service attached to this generation's invocations.
    pub(crate) fn artifacts(&self) -> &ArtifactService {
        &self.artifacts
    }

    /// Active invocation count for this provider.
    pub(crate) fn active_calls(&self) -> usize {
        self.active_calls
            .lock()
            .map(|calls| calls.len())
            .unwrap_or(0)
    }

    fn track(
        &self,
        invocation: InvocationId,
        cancellable: bool,
    ) -> Result<ActiveCallGuard<'_>, CapabilityError> {
        let mut active = self
            .active_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.insert(invocation.clone(), cancellable).is_some() {
            return Err(CapabilityError::Duplicate {
                message: format!("invocation {invocation} is already active"),
            });
        }
        drop(active);
        Ok(ActiveCallGuard {
            provider: self,
            invocation,
        })
    }

    async fn invoke_inner(
        &self,
        call: CapabilityCall<'_>,
        sink: EventSink,
        admitted: Option<&ferris_sdk::GenerationRequestLease>,
    ) -> Result<CapabilityOutput, CapabilityError> {
        let _lease = match admitted {
            Some(lease) => {
                if lease.generation_id() != self.generation.id() {
                    return Err(CapabilityError::Denied {
                        reason: format!(
                            "the request lease holds generation {}, not {}",
                            lease.generation_id(),
                            self.generation.id()
                        ),
                        policy: None,
                    });
                }
                lease.clone()
            }
            None => self.generation.try_acquire_request().map_err(|error| {
                CapabilityError::Unavailable {
                    reason: format!(
                        "provider generation {} is not admitting requests: {error}",
                        self.generation.id()
                    ),
                }
            })?,
        };
        let descriptor = self
            .descriptors
            .iter()
            .find(|descriptor| &descriptor.id == call.capability)
            .cloned()
            .ok_or_else(|| CapabilityError::NotFound {
                capability: call.capability.clone(),
            })?;
        if let Some(limit) = descriptor.limits.max_input_bytes {
            let bytes = serde_json::to_vec(&call.input)
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(u64::MAX);
            if bytes > limit {
                return Err(CapabilityError::ResourceLimit {
                    message: format!(
                        "input is {bytes} bytes; capability {} allows {limit}",
                        descriptor.id
                    ),
                });
            }
        }
        if descriptor.input_schema.is_object() {
            agent::tools::validate_args(&descriptor.input_schema, &call.input).map_err(
                |error| CapabilityError::Invalid {
                    message: format!("input for {} is invalid: {error}", descriptor.id),
                },
            )?;
        }
        let mut effective = call.context.clone();
        let descriptor_deadline = descriptor
            .limits
            .timeout_ms
            .map(|timeout| std::time::Instant::now() + std::time::Duration::from_millis(timeout));
        effective.deadline = match (effective.deadline, descriptor_deadline) {
            (Some(caller), Some(declared)) => Some(caller.min(declared)),
            (Some(caller), None) => Some(caller),
            (None, Some(declared)) => Some(declared),
            (None, None) => None,
        };
        if effective.expired(std::time::Instant::now()) {
            return Err(CapabilityError::Timeout {
                elapsed_ms: 0,
                partial: None,
            });
        }
        let _active = self.track(
            effective.invocation.clone(),
            descriptor.supports.cancellation,
        )?;
        let observer = Arc::new(AdapterObserver::new(
            sink.clone(),
            effective.invocation.to_string(),
        ));
        let deadline_ms = effective.deadline.map(|deadline| {
            let now = std::time::Instant::now();
            let now_ms = agent::capability::unix_ms();
            now_ms.saturating_add(deadline.saturating_duration_since(now).as_millis() as u64)
        });
        let runtime_call = CapabilityRuntimeCall {
            provider: self.contribution_id.clone(),
            handler: self.handler.clone(),
            capability: descriptor.id.name.clone(),
            operation: call.operation.map(str::to_string),
            input: call.input.clone(),
            context: CapabilityRuntimeContext {
                invocation_id: effective.invocation.to_string(),
                workspace: effective.workspace.to_string(),
                principal: principal_label(&effective.principal),
                deadline_ms,
                trace_id: effective.trace.trace_id.clone(),
                span_id: effective.trace.span_id.clone(),
                turn: effective.turn.as_ref().map(ToString::to_string),
                task: effective
                    .task
                    .as_ref()
                    .map(|task| task.as_str().to_string()),
            },
        };
        let result = self
            .runtime
            .invoke_capability(runtime_call, Some(observer.clone()))
            .await;
        if let Some(failure) = observer.take_failure() {
            if !sink.has_terminal() {
                let _ = sink.fail_with(&failure);
            }
            return Err(failure);
        }
        match result {
            Ok(value) => {
                let output: CapabilityOutput = serde_json::from_value(value).map_err(|error| {
                    let failure = CapabilityError::ProviderFailed {
                        message: format!("provider returned an invalid capability output: {error}"),
                    };
                    if !sink.has_terminal() {
                        let _ = sink.fail_with(&failure);
                    }
                    failure
                })?;
                self.validate_output(&descriptor, &output, &effective, &sink)?;
                if let Some(terminal) = sink.terminal()
                    && !matches!(terminal, InvocationEvent::Completed { .. })
                {
                    return Err(CapabilityError::ProviderFailed {
                        message: format!(
                            "provider emitted a non-completed terminal event {terminal:?} but returned a result"
                        ),
                    });
                }
                if !sink.has_terminal() {
                    let _ = sink.completed(output.clone());
                }
                Ok(output)
            }
            Err(error) => {
                let mapped = map_runtime_error(error, call.capability.clone());
                if let Some(terminal) = sink.terminal()
                    && matches!(terminal, InvocationEvent::Completed { .. })
                {
                    return Err(CapabilityError::ProviderFailed {
                        message: "provider emitted Completed but then failed".to_string(),
                    });
                }
                if !sink.has_terminal() {
                    let _ = sink.fail_with(&mapped);
                }
                Err(mapped)
            }
        }
    }

    fn validate_output(
        &self,
        descriptor: &CapabilityDescriptor,
        output: &CapabilityOutput,
        context: &InvocationContext,
        sink: &EventSink,
    ) -> Result<(), CapabilityError> {
        if let Some(limit) = descriptor.limits.max_output_bytes {
            let bytes = serde_json::to_vec(output)
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(u64::MAX);
            if bytes > limit {
                let failure = CapabilityError::ResourceLimit {
                    message: format!(
                        "output is {bytes} bytes; capability {} allows {limit}",
                        descriptor.id
                    ),
                };
                if !sink.has_terminal() {
                    let _ = sink.fail_with(&failure);
                }
                return Err(failure);
            }
        }
        self.artifacts
            .validate_output(output)
            .map_err(CapabilityError::from)?;
        for content in &output.content {
            if let CapabilityContent::Artifact { artifact } = content {
                agent::capability::validate_media_type(&artifact.media_type).map_err(|error| {
                    CapabilityError::Invalid {
                        message: format!("artifact media type is invalid: {error}"),
                    }
                })?;
                match self.artifacts.metadata(&artifact.id, context) {
                    Ok(_) => {}
                    Err(agent::capability::ArtifactError::NotFound(_)) => {
                        let failure = CapabilityError::ProviderFailed {
                            message: format!(
                                "provider returned an artifact {} that the host does not hold",
                                artifact.id
                            ),
                        };
                        if !sink.has_terminal() {
                            let _ = sink.fail_with(&failure);
                        }
                        return Err(failure);
                    }
                    Err(error) => {
                        let failure = CapabilityError::from(error);
                        if !sink.has_terminal() {
                            let _ = sink.fail_with(&failure);
                        }
                        return Err(failure);
                    }
                }
            }
        }
        Ok(())
    }
}

impl FerrisCapabilityProvider {
    /// Invoke using a request pin acquired from the publication view.
    pub(crate) async fn invoke_admitted(
        &self,
        call: CapabilityCall<'_>,
        sink: EventSink,
        lease: &ferris_sdk::GenerationRequestLease,
    ) -> Result<CapabilityOutput, CapabilityError> {
        self.invoke_inner(call, sink, Some(lease)).await
    }
}

/// A provider handle bound to one publication-view request pin.
pub(crate) struct PinnedFerrisCapabilityProvider {
    inner: Arc<FerrisCapabilityProvider>,
    lease: ferris_sdk::GenerationRequestLease,
}

impl PinnedFerrisCapabilityProvider {
    pub(crate) fn new(
        inner: Arc<FerrisCapabilityProvider>,
        lease: ferris_sdk::GenerationRequestLease,
    ) -> Self {
        Self { inner, lease }
    }
}

#[async_trait]
impl CapabilityProvider for PinnedFerrisCapabilityProvider {
    fn id(&self) -> &ProviderId {
        <FerrisCapabilityProvider as CapabilityProvider>::id(&self.inner)
    }

    fn kind(&self) -> ProviderKind {
        <FerrisCapabilityProvider as CapabilityProvider>::kind(&self.inner)
    }

    async fn describe(&self) -> Result<Vec<CapabilityDescriptor>, CapabilityError> {
        <FerrisCapabilityProvider as CapabilityProvider>::describe(&self.inner).await
    }

    async fn activate(&self) -> Result<(), CapabilityError> {
        <FerrisCapabilityProvider as CapabilityProvider>::activate(&self.inner).await
    }

    async fn deactivate(&self) -> Result<(), CapabilityError> {
        <FerrisCapabilityProvider as CapabilityProvider>::deactivate(&self.inner).await
    }

    async fn invoke(&self, call: CapabilityCall<'_>) -> Result<CapabilityOutput, CapabilityError> {
        let sink = EventSink::new(call.context.invocation.clone());
        self.inner.invoke_admitted(call, sink, &self.lease).await
    }

    async fn invoke_with_events(
        &self,
        call: CapabilityCall<'_>,
        events: &EventSink,
    ) -> Result<CapabilityOutput, CapabilityError> {
        self.inner
            .invoke_admitted(call, events.clone(), &self.lease)
            .await
    }

    async fn cancel(&self, invocation: &InvocationId) -> Result<(), CapabilityError> {
        <FerrisCapabilityProvider as CapabilityProvider>::cancel(&self.inner, invocation).await
    }

    async fn health(&self) -> ProviderHealth {
        <FerrisCapabilityProvider as CapabilityProvider>::health(&self.inner).await
    }
}

#[async_trait]
impl CapabilityProvider for FerrisCapabilityProvider {
    fn id(&self) -> &ProviderId {
        &self.provider_id
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Ferris
    }

    async fn describe(&self) -> Result<Vec<CapabilityDescriptor>, CapabilityError> {
        Ok(self.descriptors.to_vec())
    }

    async fn invoke(&self, call: CapabilityCall<'_>) -> Result<CapabilityOutput, CapabilityError> {
        let sink = EventSink::new(call.context.invocation.clone());
        self.invoke_inner(call, sink, None).await
    }

    async fn invoke_with_events(
        &self,
        call: CapabilityCall<'_>,
        events: &EventSink,
    ) -> Result<CapabilityOutput, CapabilityError> {
        self.invoke_inner(call, events.clone(), None).await
    }

    async fn cancel(&self, invocation: &InvocationId) -> Result<(), CapabilityError> {
        let cancellable = {
            let active = self
                .active_calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match active.get(invocation) {
                None => return Ok(()),
                Some(cancellable) => *cancellable,
            }
        };
        if !cancellable {
            return Ok(());
        }
        match self.runtime.cancel_capability(invocation.as_str()).await {
            Ok(_) => Ok(()),
            Err(ExtensionError::UnsupportedRuntime { .. }) => Ok(()),
            Err(error) => Err(CapabilityError::ProviderFailed {
                message: format!("capability cancellation failed: {error}"),
            }),
        }
    }

    async fn health(&self) -> ProviderHealth {
        match self.generation.admission() {
            ferris_sdk::GenerationAdmission::Open => ProviderHealth::Available,
            ferris_sdk::GenerationAdmission::Closed => ProviderHealth::Unavailable {
                reason: "provider generation is draining".to_string(),
            },
            ferris_sdk::GenerationAdmission::Revoked => ProviderHealth::Unavailable {
                reason: "provider generation was revoked".to_string(),
            },
        }
    }
}

fn principal_label(principal: &Principal) -> String {
    match principal {
        Principal::Local { session, preset } => format!("local:{session}:{preset}"),
        Principal::Remote { node } => format!("remote:{node}"),
    }
}

fn event_error_to_capability(error: EventError) -> CapabilityError {
    match error {
        EventError::Backpressure => CapabilityError::ResourceLimit {
            message: "provider event log is full".to_string(),
        },
        EventError::TooLarge { bytes, limit } => CapabilityError::ResourceLimit {
            message: format!("provider event is {bytes} bytes; limit is {limit}"),
        },
        EventError::TerminalAlreadyEmitted => CapabilityError::ProviderFailed {
            message: "provider emitted more than one terminal outcome".to_string(),
        },
        other => CapabilityError::ProviderFailed {
            message: format!("provider event failed: {other}"),
        },
    }
}

fn map_runtime_error(error: ExtensionError, capability: CapabilityId) -> CapabilityError {
    match error {
        ExtensionError::Timeout { .. } => CapabilityError::Timeout {
            elapsed_ms: 0,
            partial: None,
        },
        ExtensionError::NotFound { id } => CapabilityError::NotFound {
            capability: CapabilityId::new(capability.provider.clone(), id).unwrap_or(capability),
        },
        ExtensionError::Limit { message, .. } => CapabilityError::ResourceLimit { message },
        ExtensionError::MissingCapability { reason, .. } => CapabilityError::Denied {
            reason,
            policy: None,
        },
        ExtensionError::UnsupportedRuntime { kind } => CapabilityError::ProviderFailed {
            message: format!("runtime does not support capability invocation: {kind}"),
        },
        other => CapabilityError::ProviderFailed {
            message: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::capability::composition::{
        Binding, Budgets, ResolvedCapability, ResolvedComposition,
    };
    use agent::capability::descriptor::{
        CapabilityDescriptor, FeatureSet, InvocationLimits, OutputContract, Permission, Risk,
        Visibility,
    };
    use agent::capability::id::{CapabilityKind, VersionSource, WorkspaceId};
    use agent::capability::{CapabilityOutput, WorkspaceRuntime};
    use ferris_sdk::Generation;
    use ferris_sdk::GenerationAdmission;
    use semver::Version;
    use serde_json::json;
    use std::time::Duration;

    #[derive(Default)]
    struct RecordingRuntime {
        provider_calls: Mutex<Vec<(String, String, String)>>,
        cancels: Mutex<Vec<String>>,
        descriptors: Mutex<Vec<serde_json::Value>>,
        output: Mutex<serde_json::Value>,
        delay_ms: Mutex<u64>,
    }

    #[async_trait]
    impl Runtime for RecordingRuntime {
        fn kind(&self) -> ferris_sdk::types::RuntimeKind {
            ferris_sdk::types::RuntimeKind::Builtin
        }

        async fn tools(
            &self,
        ) -> Result<Vec<ferris_sdk::host_runtime::ToolDescriptor>, ExtensionError> {
            Ok(Vec::new())
        }

        async fn call_tool(
            &self,
            _name: &str,
            _arguments: serde_json::Value,
            _context: &ferris_sdk::host_runtime::CallContext,
        ) -> Result<serde_json::Value, ExtensionError> {
            Err(ExtensionError::UnsupportedRuntime {
                kind: "tool".to_string(),
            })
        }

        async fn describe_capability_handler(
            &self,
            _handler: &str,
        ) -> Result<Vec<serde_json::Value>, ExtensionError> {
            Ok(self.descriptors.lock().unwrap().clone())
        }

        async fn invoke_capability(
            &self,
            call: CapabilityRuntimeCall,
            observer: Option<Arc<dyn CapabilityEventObserver>>,
        ) -> Result<serde_json::Value, ExtensionError> {
            self.provider_calls.lock().unwrap().push((
                call.provider.clone(),
                call.handler.clone(),
                call.capability.clone(),
            ));
            if let Some(observer) = observer {
                observer.observe(
                    &call.context.invocation_id,
                    1,
                    serde_json::to_value(InvocationEvent::Started).unwrap(),
                );
                observer.observe(
                    &call.context.invocation_id,
                    2,
                    serde_json::to_value(InvocationEvent::Progress {
                        fraction: Some(0.5),
                        completed: Some(1),
                        total: Some(2),
                        unit: Some("steps".to_string()),
                        message: Some("half".to_string()),
                    })
                    .unwrap(),
                );
            }
            let delay = *self.delay_ms.lock().unwrap();
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            Ok(self.output.lock().unwrap().clone())
        }

        async fn cancel_capability(&self, invocation_id: &str) -> Result<bool, ExtensionError> {
            self.cancels.lock().unwrap().push(invocation_id.to_string());
            Ok(true)
        }
    }

    fn descriptor(provider: &str) -> CapabilityDescriptor {
        CapabilityDescriptor::new(
            CapabilityId::new(provider, "ai.image.generate").unwrap(),
            CapabilityKind::Tool,
            Version::new(1, 0, 0),
            VersionSource::Declared,
        )
        .with_display_name("Generate image")
        .with_description("Generate an image artifact")
        .with_input_schema(json!({
            "type": "object",
            "properties": { "prompt": { "type": "string" } },
            "required": ["prompt"],
            "additionalProperties": false
        }))
        .with_output(OutputContract {
            content_types: vec!["image/png".to_string()],
            schema: None,
        })
        .with_permissions(vec![Permission::new("network.http")])
        .with_risk(Risk::Medium)
        .with_limits(InvocationLimits {
            timeout_ms: Some(5_000),
            max_input_bytes: Some(4096),
            max_output_bytes: Some(1_048_576),
            max_concurrency: Some(2),
        })
        .with_supports(FeatureSet {
            streaming: false,
            cancellation: true,
            progress: true,
            jobs: false,
        })
        .with_surface(agent::capability::SurfaceName::new("generate_image"))
        .with_visibility(Visibility::Granted)
    }

    fn context() -> InvocationContext {
        InvocationContext::local(
            InvocationId::new("inv:cap"),
            Principal::Local {
                session: "s".to_string(),
                preset: "p".to_string(),
            },
            WorkspaceId::new("ws:cap").unwrap(),
        )
    }

    fn plan(
        provider: ProviderId,
        _capability: CapabilityId,
        descriptor: CapabilityDescriptor,
    ) -> ResolvedComposition {
        ResolvedComposition {
            id: "compose:ferris".into(),
            version: Version::new(1, 0, 0),
            workspace: WorkspaceId::new("ws:cap").unwrap(),
            capabilities: vec![ResolvedCapability {
                descriptor,
                binding: Binding::Local { provider },
                decision: None,
            }],
            skipped: Vec::new(),
            budgets: Budgets::default(),
        }
    }

    #[tokio::test]
    async fn a_rust_extension_provider_executes_through_the_capability_workspace() {
        let runtime = Arc::new(RecordingRuntime::default());
        let decl = descriptor("image");
        *runtime.descriptors.lock().unwrap() = vec![serde_json::to_value(&decl).unwrap()];
        *runtime.output.lock().unwrap() =
            serde_json::to_value(CapabilityOutput::text("done")).unwrap();
        let declared = ContributedCapabilityProvider {
            contribution_id: "image".to_string(),
            handler: "image".to_string(),
            display_name: "Image".to_string(),
            description: "Images".to_string(),
            descriptors: vec![decl.clone()],
        };
        let dyn_runtime: Arc<dyn Runtime> = Arc::clone(&runtime) as Arc<dyn Runtime>;
        validate_provider_handshake(&dyn_runtime, std::slice::from_ref(&declared))
            .await
            .expect("handshake");
        let generation = Generation::new(ExtensionId::parse("com.example.images").unwrap());
        let providers = build_providers(
            generation.clone(),
            &[declared],
            runtime.clone() as Arc<dyn Runtime>,
            &ExtensionId::parse("com.example.images").unwrap(),
            None,
            TrustLevel::Local,
        );
        let provider = providers[0].clone();
        let scope_descriptor = provider.descriptors()[0].clone();
        let runtime_ws = WorkspaceRuntime::instantiate(
            plan(
                provider.id().clone(),
                scope_descriptor.id.clone(),
                scope_descriptor,
            ),
            &[provider.clone() as Arc<dyn CapabilityProvider>],
        )
        .expect("workspace");
        let output = runtime_ws
            .invoke(
                &provider.descriptors()[0].id,
                json!({ "prompt": "a cat" }),
                &context(),
            )
            .await
            .expect("invocation");
        assert_eq!(output, CapabilityOutput::text("done"));
        let calls = runtime.provider_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "image");
        assert_eq!(calls[0].1, "image");
        assert_eq!(calls[0].2, "ai.image.generate");
    }

    #[tokio::test]
    async fn events_are_forwarded_to_the_bounded_sink() {
        let runtime = Arc::new(RecordingRuntime::default());
        let decl = descriptor("image");
        *runtime.descriptors.lock().unwrap() = vec![serde_json::to_value(&decl).unwrap()];
        *runtime.output.lock().unwrap() =
            serde_json::to_value(CapabilityOutput::text("done")).unwrap();
        let generation = Generation::new(ExtensionId::parse("com.example.images").unwrap());
        let provider = build_providers(
            generation,
            &[ContributedCapabilityProvider {
                contribution_id: "image".to_string(),
                handler: "image".to_string(),
                display_name: String::new(),
                description: String::new(),
                descriptors: vec![decl],
            }],
            runtime.clone() as Arc<dyn Runtime>,
            &ExtensionId::parse("com.example.images").unwrap(),
            None,
            TrustLevel::Local,
        )[0]
        .clone();
        let sink = EventSink::new(InvocationId::new("inv:cap"));
        let output = provider
            .invoke_with_events(
                CapabilityCall {
                    capability: &provider.descriptors()[0].id,
                    operation: None,
                    input: json!({ "prompt": "a cat" }),
                    context: &context(),
                },
                &sink,
            )
            .await
            .expect("invocation");
        assert_eq!(output, CapabilityOutput::text("done"));
        let events = sink.all_events();
        assert_eq!(events.len(), 3);
        assert!(matches!(events[0].event, InvocationEvent::Started));
        assert!(matches!(events[1].event, InvocationEvent::Progress { .. }));
        assert!(matches!(events[2].event, InvocationEvent::Completed { .. }));
        assert!(
            events
                .windows(2)
                .all(|pair| pair[1].sequence > pair[0].sequence)
        );
        assert_eq!(sink.terminal().map(|event| event.is_terminal()), Some(true));
    }

    #[tokio::test]
    async fn cancellation_reaches_the_exact_provider_invocation() {
        let runtime = Arc::new(RecordingRuntime::default());
        let decl = descriptor("image");
        *runtime.descriptors.lock().unwrap() = vec![serde_json::to_value(&decl).unwrap()];
        *runtime.output.lock().unwrap() =
            serde_json::to_value(CapabilityOutput::text("done")).unwrap();
        *runtime.delay_ms.lock().unwrap() = 5_000;
        let generation = Generation::new(ExtensionId::parse("com.example.images").unwrap());
        let provider = build_providers(
            generation,
            &[ContributedCapabilityProvider {
                contribution_id: "image".to_string(),
                handler: "image".to_string(),
                display_name: String::new(),
                description: String::new(),
                descriptors: vec![decl],
            }],
            runtime.clone() as Arc<dyn Runtime>,
            &ExtensionId::parse("com.example.images").unwrap(),
            None,
            TrustLevel::Local,
        )[0]
        .clone();
        let capability = provider.descriptors()[0].id.clone();
        let scope_descriptor = provider.descriptors()[0].clone();
        let runtime_ws = Arc::new(
            WorkspaceRuntime::instantiate(
                plan(provider.id().clone(), capability.clone(), scope_descriptor),
                &[provider.clone() as Arc<dyn CapabilityProvider>],
            )
            .expect("workspace"),
        );
        let ctx = context();
        let cancel = ctx.cancel.clone();
        let invoked = {
            let runtime_ws = Arc::clone(&runtime_ws);
            let capability = capability.clone();
            let ctx = ctx.clone();
            tokio::spawn(async move {
                runtime_ws
                    .invoke(&capability, json!({ "prompt": "slow" }), &ctx)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
        let outcome = invoked.await.expect("join");
        assert!(matches!(outcome, Err(CapabilityError::Cancelled)));
        let cancels = runtime.cancels.lock().unwrap().clone();
        assert_eq!(cancels, vec!["inv:cap".to_string()]);
        assert_eq!(provider.active_calls(), 0);
    }

    #[tokio::test]
    async fn a_closed_generation_rejects_new_admissions() {
        let runtime = Arc::new(RecordingRuntime::default());
        let decl = descriptor("image");
        *runtime.descriptors.lock().unwrap() = vec![serde_json::to_value(&decl).unwrap()];
        *runtime.output.lock().unwrap() =
            serde_json::to_value(CapabilityOutput::text("done")).unwrap();
        let generation = Generation::new(ExtensionId::parse("com.example.images").unwrap());
        let provider = build_providers(
            generation.clone(),
            &[ContributedCapabilityProvider {
                contribution_id: "image".to_string(),
                handler: "image".to_string(),
                display_name: String::new(),
                description: String::new(),
                descriptors: vec![decl],
            }],
            runtime as Arc<dyn Runtime>,
            &ExtensionId::parse("com.example.images").unwrap(),
            None,
            TrustLevel::Local,
        )[0]
        .clone();
        generation.close_admission();
        assert_eq!(generation.admission(), GenerationAdmission::Closed);
        let outcome = provider
            .invoke(CapabilityCall {
                capability: &provider.descriptors()[0].id,
                operation: None,
                input: json!({ "prompt": "a cat" }),
                context: &context(),
            })
            .await;
        assert!(matches!(outcome, Err(CapabilityError::Unavailable { .. })));
        assert!(matches!(
            provider.health().await,
            ProviderHealth::Unavailable { .. }
        ));
    }

    #[tokio::test]
    async fn a_provider_returns_an_authorized_artifact_through_the_workspace() {
        let runtime = Arc::new(RecordingRuntime::default());
        let decl = descriptor("image");
        *runtime.descriptors.lock().unwrap() = vec![serde_json::to_value(&decl).unwrap()];
        let generation = Generation::new(ExtensionId::parse("com.example.images").unwrap());
        let provider = build_providers(
            generation,
            &[ContributedCapabilityProvider {
                contribution_id: "image".to_string(),
                handler: "image".to_string(),
                display_name: "Image".to_string(),
                description: "Images".to_string(),
                descriptors: vec![decl],
            }],
            runtime.clone() as Arc<dyn Runtime>,
            &ExtensionId::parse("com.example.images").unwrap(),
            None,
            TrustLevel::Local,
        )[0]
        .clone();
        let invocation = context();
        let artifact = provider
            .artifacts()
            .put_bytes(
                agent::capability::ArtifactUploadMeta::new("image/png").with_format("png"),
                b"\x89PNG\r\n\x1a\nprovider output",
                &invocation,
            )
            .expect("upload");
        *runtime.output.lock().unwrap() =
            serde_json::to_value(CapabilityOutput::artifact(artifact.clone())).unwrap();
        let capability = provider.descriptors()[0].id.clone();
        let scope_descriptor = provider.descriptors()[0].clone();
        let workspace = WorkspaceRuntime::instantiate(
            plan(provider.id().clone(), capability.clone(), scope_descriptor),
            &[provider.clone() as Arc<dyn CapabilityProvider>],
        )
        .expect("workspace");
        let output = workspace
            .invoke(&capability, json!({ "prompt": "a cat" }), &invocation)
            .await
            .expect("invocation");
        assert!(matches!(
            &output.content[0],
            CapabilityContent::Artifact { artifact: returned } if returned.id == artifact.id
        ));
        let bytes = provider
            .artifacts()
            .read_bytes(&artifact.id, &invocation)
            .expect("owner reads");
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\nprovider output");
        let stranger = InvocationContext::local(
            InvocationId::new("inv:stranger"),
            Principal::Local {
                session: "other".to_string(),
                preset: "other".to_string(),
            },
            WorkspaceId::new("ws:other").unwrap(),
        );
        assert!(matches!(
            provider.artifacts().read_bytes(&artifact.id, &stranger),
            Err(agent::capability::ArtifactError::Unauthorized { .. })
        ));
    }

    #[tokio::test]
    async fn descriptor_files_load_from_manifest_and_broadening_fails() {
        let unique = format!(
            "bsh-cap-provider-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default()
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(root.join("providers")).expect("providers dir");
        let decl = descriptor("image");
        let provider_descriptor = ProviderDescriptor::new("image", vec![decl.clone()])
            .with_display_name("Image")
            .with_description("Images");
        std::fs::write(
            root.join("providers/image.json"),
            provider_descriptor
                .to_json_pretty()
                .expect("descriptor json"),
        )
        .expect("write descriptor");
        let manifest_text = |capabilities: &str| {
            format!(
                r#"
schema_version = "2.0"
[extension]
id = "com.example.images"
name = "Images"
version = "1.0.0"
description = "Images"
[compatibility]
host = ">=3.0.0"
extension_api = ">=1.0.0"
[runtime]
kind = "process"
config = {{ entry = "python3", args = ["server.py"] }}
[capabilities]
required = [{capabilities}]
[[contribution]]
kind = "capability-provider"
id = "image"
[contribution.payload]
descriptor = "providers/image.json"
handler = "image"
protocol = "1"
"#
            )
        };
        std::fs::write(
            root.join("extension.toml"),
            manifest_text(r#""network.http""#),
        )
        .expect("manifest");
        let manifest = ferris_sdk::manifest_v2::load_package_manifest(&root).expect("manifest");
        let providers = load_capability_providers(&manifest, &root).expect("load providers");
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].descriptors, vec![decl.clone()]);

        // A permission not declared in the manifest broadens authority.
        std::fs::write(root.join("extension.toml"), manifest_text("")).expect("manifest");
        let manifest = ferris_sdk::manifest_v2::load_package_manifest(&root).expect("manifest");
        let error = load_capability_providers(&manifest, &root).expect_err("broadening fails");
        assert!(error.contains("broadens"), "{error}");

        // The runtime handshake rejects a broadened descriptor even when the
        // file matches the manifest.
        let runtime = Arc::new(RecordingRuntime::default());
        let mut broadened = decl;
        broadened.limits.max_output_bytes = Some(999_999_999);
        *runtime.descriptors.lock().unwrap() = vec![serde_json::to_value(&broadened).unwrap()];
        let dyn_runtime: Arc<dyn Runtime> = runtime as Arc<dyn Runtime>;
        let error = validate_provider_handshake(&dyn_runtime, &providers)
            .await
            .expect_err("handshake mismatch");
        assert!(error.contains("do not match"), "{error}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
