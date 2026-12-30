//! Modality-neutral capability provider authoring contract.
//!
//! An extension declares a `capability-provider` contribution in its manifest,
//! exposes a named [`CapabilityHandler`] at activation time, and ships a
//! provider descriptor JSON validated against the shared capability schema.

use std::sync::Arc;
use std::time::{Duration, Instant};

use capability::artifact::{
    ArtifactDownload, ArtifactError, ArtifactRef, ArtifactService, ArtifactUpload,
    ArtifactUploadMeta,
};
use capability::context::{CancelToken, InvocationContext, InvocationId, TraceContext};
use capability::descriptor::{CapabilityDescriptor, validate_descriptor};
use capability::events::{EventError, EventSink, InvocationEvent};
use capability::id::CapabilityId;
use capability::provider::{CapabilityOutput, CapabilityOutput as Output};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contribution::{ContributionSpec, kinds};
use crate::error::{ExtError, Result, invalid_input};

/// Largest capabilities one provider descriptor may declare.
pub const MAX_PROVIDER_CAPABILITIES: usize = 256;

/// A provider descriptor document shipped beside an extension.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    /// Provider id inside the extension; must match the contribution id.
    #[serde(default)]
    pub provider: String,
    /// Human-readable provider name.
    #[serde(default)]
    pub display_name: String,
    /// Human-readable provider description.
    #[serde(default)]
    pub description: String,
    /// One or more shared capability descriptors.
    pub capabilities: Vec<CapabilityDescriptor>,
}

impl ProviderDescriptor {
    /// Build a provider descriptor.
    pub fn new(provider: impl Into<String>, capabilities: Vec<CapabilityDescriptor>) -> Self {
        Self {
            provider: provider.into(),
            display_name: String::new(),
            description: String::new(),
            capabilities,
        }
    }

    /// Set the display name.
    #[must_use]
    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = name.into();
        self
    }

    /// Set the description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Parse and validate a descriptor document.
    pub fn parse(raw: &str) -> Result<Self> {
        let descriptor: Self = serde_json::from_str(raw).map_err(|error| {
            invalid_input(format!("provider descriptor is not valid JSON: {error}"))
        })?;
        descriptor.validate()?;
        Ok(descriptor)
    }

    /// Validate provider identity, capability uniqueness and descriptor bounds.
    pub fn validate(&self) -> Result<()> {
        if self.provider.is_empty()
            || self.provider.len() > 64
            || !self.provider.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
            })
        {
            return Err(invalid_input(
                "provider descriptor provider must be 1..=64 identifier characters",
            ));
        }
        if self.display_name.len() > 128 {
            return Err(invalid_input(
                "provider descriptor display_name must be at most 128 bytes",
            ));
        }
        if self.description.len() > 4_096 {
            return Err(invalid_input(
                "provider descriptor description must be at most 4096 bytes",
            ));
        }
        if self.capabilities.is_empty() || self.capabilities.len() > MAX_PROVIDER_CAPABILITIES {
            return Err(invalid_input(format!(
                "provider descriptor must declare 1..={MAX_PROVIDER_CAPABILITIES} capabilities"
            )));
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut surfaces = std::collections::BTreeSet::new();
        for capability in &self.capabilities {
            if capability.id.provider.as_str() != self.provider {
                return Err(invalid_input(format!(
                    "capability {} names provider {}, not {}",
                    capability.id, capability.id.provider, self.provider
                )));
            }
            if !ids.insert(capability.id.name.clone()) {
                return Err(invalid_input(format!(
                    "duplicate capability id {}",
                    capability.id
                )));
            }
            if !surfaces.insert(capability.surface.as_str().to_string()) {
                return Err(invalid_input(format!(
                    "duplicate capability surface {}",
                    capability.surface
                )));
            }
            validate_descriptor(capability).map_err(|error| invalid_input(error.to_string()))?;
        }
        Ok(())
    }

    /// Validate against the contribution id the manifest declared.
    pub fn validate_for_contribution(&self, contribution_id: &str) -> Result<()> {
        self.validate()?;
        if self.provider != contribution_id {
            return Err(invalid_input(format!(
                "provider descriptor names provider {:?}, not contribution {contribution_id:?}",
                self.provider
            )));
        }
        Ok(())
    }

    /// Pretty JSON used for the shipped descriptor file.
    pub fn to_json_pretty(&self) -> Result<String> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(|error| invalid_input(error.to_string()))
    }
}

/// A manifest contribution declaration for one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityProviderDeclaration {
    /// Provider id inside the extension.
    pub id: String,
    /// Runtime-exposed handler id.
    pub handler: String,
    /// Package-relative descriptor path.
    pub descriptor: String,
    /// Capability provider protocol version.
    pub protocol: String,
}

impl CapabilityProviderDeclaration {
    /// Build a declaration with protocol version 1.
    pub fn new(
        id: impl Into<String>,
        handler: impl Into<String>,
        descriptor: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            handler: handler.into(),
            descriptor: descriptor.into(),
            protocol: "1".to_string(),
        }
    }

    /// Convert to a Manifest 2.0 contribution spec.
    pub fn contribution(self) -> ContributionSpec {
        ContributionSpec::capability_provider(self.id, self.handler, self.descriptor)
    }
}

/// Owned invocation input passed to an author handler.
#[derive(Debug, Clone, PartialEq)]
pub struct CapabilityInvocation {
    /// The provider-qualified capability id.
    pub capability: CapabilityId,
    /// Optional operation name.
    pub operation: Option<String>,
    /// Validated structured input.
    pub input: Value,
}

/// Author-facing invocation context.
#[derive(Debug, Clone)]
pub struct ExtensionInvocationContext {
    /// The invocation identity.
    pub invocation: InvocationId,
    /// The workspace identity.
    pub workspace: String,
    /// A safe principal label.
    pub principal: String,
    /// The capability id being invoked.
    pub capability: String,
    /// The optional operation.
    pub operation: Option<String>,
    /// Absolute deadline, when any.
    pub deadline: Option<Instant>,
    /// Per-invocation cancellation.
    pub cancel: CancelToken,
    /// Trace correlation.
    pub trace: TraceContext,
    host: Option<InvocationContext>,
    artifacts: Option<ArtifactService>,
}

impl ExtensionInvocationContext {
    /// Build a context without a host artifact service.
    pub fn new(
        invocation: InvocationId,
        workspace: impl Into<String>,
        principal: impl Into<String>,
        capability: impl Into<String>,
        operation: Option<String>,
    ) -> Self {
        Self {
            invocation,
            workspace: workspace.into(),
            principal: principal.into(),
            capability: capability.into(),
            operation,
            deadline: None,
            cancel: CancelToken::new(),
            trace: TraceContext::default(),
            host: None,
            artifacts: None,
        }
    }

    /// Attach the host invocation context used for artifact authorization.
    #[must_use]
    pub fn with_host_context(mut self, host: InvocationContext) -> Self {
        self.invocation = host.invocation.clone();
        self.deadline = host.deadline;
        self.cancel = host.cancel.clone();
        self.trace = host.trace.clone();
        self.host = Some(host);
        self
    }

    /// Attach the host-managed artifact service.
    #[must_use]
    pub fn with_artifacts(mut self, artifacts: ArtifactService) -> Self {
        self.artifacts = Some(artifacts);
        self
    }

    /// Whether cancellation was signalled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Remaining time before the deadline, when one exists.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    fn artifact_parts(
        &self,
    ) -> std::result::Result<(&ArtifactService, &InvocationContext), ArtifactError> {
        let artifacts = self
            .artifacts
            .as_ref()
            .ok_or_else(|| ArtifactError::Invalid {
                message: "no artifact service is attached to this invocation".to_string(),
            })?;
        let host = self.host.as_ref().ok_or_else(|| ArtifactError::Invalid {
            message: "no host context is attached to this invocation".to_string(),
        })?;
        Ok((artifacts, host))
    }

    /// Begin an authorized streaming artifact upload.
    pub fn begin_artifact_upload(
        &self,
        meta: ArtifactUploadMeta,
    ) -> std::result::Result<ArtifactUpload, ArtifactError> {
        let (artifacts, host) = self.artifact_parts()?;
        artifacts.begin_upload(meta, host)
    }

    /// Upload bounded bytes as an authentic host-managed artifact.
    pub fn upload_artifact(
        &self,
        meta: ArtifactUploadMeta,
        bytes: &[u8],
    ) -> std::result::Result<ArtifactRef, ArtifactError> {
        let (artifacts, host) = self.artifact_parts()?;
        artifacts.put_bytes(meta, bytes, host)
    }

    /// Open an authorized streaming artifact download.
    pub fn open_artifact_download(
        &self,
        id: &capability::ArtifactId,
    ) -> std::result::Result<ArtifactDownload, ArtifactError> {
        let (artifacts, host) = self.artifact_parts()?;
        artifacts.open_download(id, host)
    }

    /// Read an authorized artifact.
    pub fn read_artifact(
        &self,
        id: &capability::ArtifactId,
    ) -> std::result::Result<Vec<u8>, ArtifactError> {
        let (artifacts, host) = self.artifact_parts()?;
        artifacts.read_bytes(id, host)
    }
}

/// Structured provider failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionCapabilityError {
    /// Stable lower-case error code.
    pub code: String,
    /// Safe message shown to the caller.
    pub message: String,
    /// Whether a retry may succeed.
    pub retryable: bool,
}

impl ExtensionCapabilityError {
    /// Build a structured failure.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
        }
    }

    /// A malformed request.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid", message)
    }

    /// A policy denial.
    pub fn denied(message: impl Into<String>) -> Self {
        Self::new("denied", message)
    }

    /// A temporary unavailability.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            retryable: true,
            ..Self::new("unavailable", message)
        }
    }

    /// A cancellation acknowledgement.
    pub fn cancelled() -> Self {
        Self::new("cancelled", "cancelled")
    }

    /// A provider-side failure.
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new("provider_failed", message)
    }

    /// Mark this failure retryable.
    #[must_use]
    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
}

impl std::fmt::Display for ExtensionCapabilityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ExtensionCapabilityError {}

/// Author-facing event sink wrapper.
#[derive(Clone, Debug)]
pub struct CapabilityEventSink {
    sink: EventSink,
}

impl CapabilityEventSink {
    /// Wrap one host event sink.
    pub fn new(sink: EventSink) -> Self {
        Self { sink }
    }

    /// The underlying host sink.
    pub fn inner(&self) -> &EventSink {
        &self.sink
    }

    /// Emit one event.
    pub fn emit(&self, event: InvocationEvent) -> std::result::Result<u64, EventError> {
        self.sink.emit(event)
    }

    /// Emit `Started`.
    pub fn started(&self) -> std::result::Result<u64, EventError> {
        self.sink.started()
    }

    /// Emit advisory progress.
    pub fn progress(
        &self,
        fraction: Option<f64>,
        completed: Option<u64>,
        total: Option<u64>,
        message: Option<impl Into<String>>,
    ) -> std::result::Result<u64, EventError> {
        self.sink
            .progress(fraction, completed, total, None::<String>, message)
    }

    /// Emit a bounded output chunk.
    pub fn output_chunk(
        &self,
        sequence: u64,
        content_type: impl Into<String>,
        data: impl Into<Vec<u8>>,
    ) -> std::result::Result<u64, EventError> {
        self.sink.output_chunk(sequence, content_type, data)
    }

    /// Emit an available artifact.
    pub fn artifact(&self, artifact: ArtifactRef) -> std::result::Result<u64, EventError> {
        self.sink.artifact_available(artifact)
    }

    /// Emit a warning.
    pub fn warning(
        &self,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> std::result::Result<u64, EventError> {
        self.sink.warning(code, message)
    }

    /// Emit the terminal completion.
    pub fn completed(&self, output: CapabilityOutput) -> std::result::Result<u64, EventError> {
        self.sink.completed(output)
    }

    /// Emit the terminal failure.
    pub fn failed(
        &self,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> std::result::Result<u64, EventError> {
        self.sink.failed(code, message, false)
    }

    /// Emit the terminal cancellation.
    pub fn cancelled(&self) -> std::result::Result<u64, EventError> {
        self.sink.cancelled()
    }

    /// Emit the terminal timeout.
    pub fn timed_out(&self) -> std::result::Result<u64, EventError> {
        self.sink.timed_out()
    }
}

/// One executable capability handler contributed by an extension.
#[async_trait::async_trait]
pub trait CapabilityHandler: Send + Sync {
    /// The capabilities this handler exposes.
    fn descriptors(&self) -> Vec<CapabilityDescriptor>;

    /// Execute one invocation.
    async fn invoke(
        &self,
        call: CapabilityInvocation,
        context: ExtensionInvocationContext,
        events: CapabilityEventSink,
    ) -> std::result::Result<Output, ExtensionCapabilityError>;

    /// Stop one exact in-flight invocation, when still running.
    async fn cancel(
        &self,
        _invocation: InvocationId,
    ) -> std::result::Result<(), ExtensionCapabilityError> {
        Ok(())
    }
}

/// A handler bound to the handler id declared in the manifest.
#[derive(Clone)]
pub struct NamedCapabilityHandler {
    /// The handler id declared by the capability-provider contribution.
    pub handler: String,
    /// The implementation.
    pub implementation: Arc<dyn CapabilityHandler>,
}

impl NamedCapabilityHandler {
    /// Bind one handler implementation to its declared id.
    pub fn new(handler: impl Into<String>, implementation: Arc<dyn CapabilityHandler>) -> Self {
        Self {
            handler: handler.into(),
            implementation,
        }
    }
}

impl std::fmt::Debug for NamedCapabilityHandler {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NamedCapabilityHandler")
            .field("handler", &self.handler)
            .finish_non_exhaustive()
    }
}

/// Runtime binding check: every declared handler must exist and no undeclared
/// handler may be exposed.
pub fn validate_handler_binding(
    declared: &[String],
    registered: &[NamedCapabilityHandler],
) -> Result<()> {
    let mut offered = std::collections::BTreeSet::new();
    for handler in registered {
        if handler.handler.trim().is_empty() {
            return Err(invalid_input("capability handler id must not be empty"));
        }
        if !offered.insert(handler.handler.as_str()) {
            return Err(invalid_input(format!(
                "duplicate capability handler {:?}",
                handler.handler
            )));
        }
    }
    for handler in declared {
        if !offered.contains(handler.as_str()) {
            return Err(invalid_input(format!(
                "manifest declares capability handler {handler:?}, but the extension did not register it"
            )));
        }
    }
    for handler in &offered {
        if !declared.iter().any(|id| id == handler) {
            return Err(invalid_input(format!(
                "extension registered undeclared capability handler {handler:?}"
            )));
        }
    }
    Ok(())
}

/// Convert a handler error into the generic extension error.
pub fn handler_error(error: ExtensionCapabilityError) -> ExtError {
    ExtError {
        code: crate::ErrorCode::Runtime,
        message: error.to_string(),
        details: serde_json::json!({
            "capabilityCode": error.code,
            "retryable": error.retryable,
        }),
    }
}

/// Author helper to build a provider contribution from the standard kinds.
pub fn provider_contribution(
    id: impl Into<String>,
    handler: impl Into<String>,
    descriptor: impl Into<String>,
) -> ContributionSpec {
    ContributionSpec::new(kinds::CAPABILITY_PROVIDER, id)
        .payload(capability_provider_payload(handler, descriptor))
}

fn capability_provider_payload(
    handler: impl Into<String>,
    descriptor: impl Into<String>,
) -> toml::Value {
    let mut payload = toml::map::Map::new();
    payload.insert(
        "descriptor".to_string(),
        toml::Value::String(descriptor.into()),
    );
    payload.insert("handler".to_string(), toml::Value::String(handler.into()));
    payload.insert("protocol".to_string(), toml::Value::String("1".to_string()));
    toml::Value::Table(payload)
}
