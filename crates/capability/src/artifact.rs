//! Host-managed artifacts exchanged between providers and callers.
//!
//! An [`ArtifactRef`] is an opaque handle resolved by [`ArtifactService`].
//! Storage paths are never part of the public identity, and every transfer is
//! authorized against the caller's workspace and delegation before bytes move.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::context::{InvocationContext, InvocationId, Principal};
use crate::error::CapabilityError;
use crate::id::{NodeId, ProviderId, WorkspaceId};
use crate::provider::CapabilityOutput;

/// Opaque host-issued artifact identity. It never encodes a storage path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ArtifactId(String);

impl ArtifactId {
    /// Build an artifact id.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ArtifactId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for ArtifactId {
    type Err = ArtifactError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty() || value.len() > 128 || value.contains('/') || value.contains('\\') {
            return Err(ArtifactError::Invalid {
                message: "artifact id must be 1..=128 opaque characters".to_string(),
            });
        }
        Ok(Self(value.to_string()))
    }
}

/// Approved digest algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestAlgorithm {
    /// SHA-256.
    Sha256,
}

/// A digest over the artifact bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactDigest {
    /// The algorithm.
    pub algorithm: DigestAlgorithm,
    /// Lower-case hex digest.
    pub value: String,
}

impl ArtifactDigest {
    /// Build a digest record.
    pub fn new(algorithm: DigestAlgorithm, value: impl Into<String>) -> Self {
        Self {
            algorithm,
            value: value.into(),
        }
    }
}

/// Opaque custody location: which node holds the bytes, never a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactCustody {
    /// The custody node, when remote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeId>,
    /// An opaque host reference resolved only by the custody node.
    pub opaque: String,
}

/// Where an artifact came from, when policy allows recording it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactProvenance {
    /// The provider that produced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    /// The invocation that produced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation: Option<InvocationId>,
    /// Input artifacts it was derived from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<ArtifactId>,
}

/// One shared artifact descriptor used locally, by extensions and by Federation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    /// Opaque host-issued identity.
    pub id: ArtifactId,
    /// Media type declared and validated by the host.
    pub media_type: String,
    /// Optional format label (for example `png`, `mp4`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Size in bytes, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Integrity digest, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<ArtifactDigest>,
    /// Display name for UI surfaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Creation time in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<u64>,
    /// Expiry time in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// Opaque custody reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody: Option<ArtifactCustody>,
    /// Provenance, when policy allows recording it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ArtifactProvenance>,
}

impl ArtifactRef {
    /// Start a reference with the opaque identity and media type.
    pub fn new(id: ArtifactId, media_type: impl Into<String>) -> Self {
        Self {
            id,
            media_type: media_type.into(),
            format: None,
            size_bytes: None,
            digest: None,
            display_name: None,
            created_at_ms: None,
            expires_at_ms: None,
            custody: None,
            provenance: None,
        }
    }

    /// Set the format label.
    #[must_use]
    pub fn with_format(mut self, format: impl Into<String>) -> Self {
        self.format = Some(format.into());
        self
    }

    /// Set the byte size.
    #[must_use]
    pub fn with_size(mut self, bytes: u64) -> Self {
        self.size_bytes = Some(bytes);
        self
    }

    /// Set the digest.
    #[must_use]
    pub fn with_digest(mut self, digest: ArtifactDigest) -> Self {
        self.digest = Some(digest);
        self
    }

    /// Set the display name.
    #[must_use]
    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    /// Set the expiry.
    #[must_use]
    pub fn with_expiry(mut self, expires_at_ms: u64) -> Self {
        self.expires_at_ms = Some(expires_at_ms);
        self
    }

    /// Set the custody reference.
    #[must_use]
    pub fn with_custody(mut self, custody: ArtifactCustody) -> Self {
        self.custody = Some(custody);
        self
    }

    /// Set the provenance.
    #[must_use]
    pub fn with_provenance(mut self, provenance: ArtifactProvenance) -> Self {
        self.provenance = Some(provenance);
        self
    }

    /// Whether the artifact is expired at the given time.
    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms.is_some_and(|expires| expires <= now_ms)
    }
}

/// One artifact failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArtifactError {
    /// The request contradicted the artifact contract.
    #[error("invalid artifact request: {message}")]
    Invalid {
        /// What was wrong.
        message: String,
    },
    /// The artifact does not exist.
    #[error("artifact not found: {0}")]
    NotFound(ArtifactId),
    /// The caller may not access the artifact.
    #[error("artifact access denied: {reason}")]
    Unauthorized {
        /// Why the access was refused.
        reason: String,
    },
    /// The access has been revoked.
    #[error("artifact handle was revoked")]
    Revoked,
    /// The artifact expired.
    #[error("artifact expired")]
    Expired,
    /// A quota refused the upload or artifact.
    #[error("artifact quota exceeded: {resource}")]
    QuotaExceeded {
        /// Which quota.
        resource: &'static str,
    },
    /// The declared media type does not match the bytes.
    #[error("artifact media type {declared} does not match detected {detected}")]
    MimeMismatch {
        /// The declared media type.
        declared: String,
        /// The detected media type.
        detected: String,
    },
    /// The bytes failed integrity verification.
    #[error("artifact integrity check failed")]
    Integrity,
}

impl From<ArtifactError> for CapabilityError {
    fn from(error: ArtifactError) -> Self {
        match error {
            ArtifactError::Invalid { message } => CapabilityError::Invalid { message },
            ArtifactError::NotFound(id) => CapabilityError::NotFound {
                capability: crate::id::CapabilityId::new(ProviderId::new("artifact"), id.as_str())
                    .expect("artifact ids are non-empty"),
            },
            ArtifactError::Unauthorized { reason } => CapabilityError::Denied {
                reason,
                policy: None,
            },
            ArtifactError::Revoked => CapabilityError::Denied {
                reason: "artifact handle was revoked".to_string(),
                policy: None,
            },
            ArtifactError::Expired => CapabilityError::Denied {
                reason: "artifact expired".to_string(),
                policy: None,
            },
            ArtifactError::QuotaExceeded { resource } => CapabilityError::ResourceLimit {
                message: format!("artifact quota exceeded: {resource}"),
            },
            ArtifactError::MimeMismatch { declared, detected } => CapabilityError::Invalid {
                message: format!(
                    "artifact media type {declared} does not match detected {detected}"
                ),
            },
            ArtifactError::Integrity => CapabilityError::ProviderFailed {
                message: "artifact integrity check failed".to_string(),
            },
        }
    }
}

/// Largest chunk one remote artifact read may request.
pub const MAX_ARTIFACT_TRANSFER_CHUNK: usize = 64 * 1024;

/// Host-enforced artifact quotas and inline limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactQuotas {
    /// Largest single artifact in bytes.
    pub max_bytes_per_artifact: u64,
    /// Largest total retained artifact bytes.
    pub max_total_bytes: u64,
    /// Largest number of retained artifacts.
    pub max_artifacts: usize,
    /// Largest number of concurrent pending uploads.
    pub max_pending_uploads: usize,
    /// Largest inline content payload before an ArtifactRef is required.
    pub max_inline_bytes: u64,
    /// Allowed media types, when restricted.
    #[serde(default)]
    pub allowed_media_types: Option<Vec<String>>,
    /// Default retention window from upload time, when any.
    #[serde(default)]
    pub default_retention_ms: Option<u64>,
}

impl Default for ArtifactQuotas {
    fn default() -> Self {
        Self {
            max_bytes_per_artifact: 64 * 1024 * 1024,
            max_total_bytes: 512 * 1024 * 1024,
            max_artifacts: 1_024,
            max_pending_uploads: 16,
            max_inline_bytes: 64 * 1024,
            allowed_media_types: None,
            default_retention_ms: Some(24 * 60 * 60 * 1_000),
        }
    }
}

/// Metadata supplied when an upload starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactUploadMeta {
    /// Declared media type, validated against the bytes on finish.
    pub media_type: String,
    /// Optional format label.
    #[serde(default)]
    pub format: Option<String>,
    /// Optional display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Optional expiry time in epoch milliseconds.
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
    /// Optional provenance.
    #[serde(default)]
    pub provenance: Option<ArtifactProvenance>,
}

impl ArtifactUploadMeta {
    /// Start metadata with a declared media type.
    pub fn new(media_type: impl Into<String>) -> Self {
        Self {
            media_type: media_type.into(),
            format: None,
            display_name: None,
            expires_at_ms: None,
            provenance: None,
        }
    }

    /// Set the format label.
    #[must_use]
    pub fn with_format(mut self, format: impl Into<String>) -> Self {
        self.format = Some(format.into());
        self
    }

    /// Set the display name.
    #[must_use]
    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    /// Set the expiry time.
    #[must_use]
    pub fn with_expiry(mut self, expires_at_ms: u64) -> Self {
        self.expires_at_ms = Some(expires_at_ms);
        self
    }

    /// Set explicit provenance.
    #[must_use]
    pub fn with_provenance(mut self, provenance: ArtifactProvenance) -> Self {
        self.provenance = Some(provenance);
        self
    }
}

struct StoredArtifact {
    reference: ArtifactRef,
    bytes: Vec<u8>,
    workspace: WorkspaceId,
    revoked: bool,
    remote_grants: BTreeMap<NodeId, u64>,
}

#[derive(Clone)]
struct PendingUpload {
    id: ArtifactId,
    workspace: WorkspaceId,
    principal: Principal,
    invocation: InvocationId,
    meta: ArtifactUploadMeta,
    bytes: Vec<u8>,
    expires_at_ms: Option<u64>,
}

struct State {
    artifacts: BTreeMap<ArtifactId, StoredArtifact>,
    pending: BTreeMap<ArtifactId, PendingUpload>,
    total_bytes: u64,
    next_id: u64,
}

/// A host-managed artifact service with streaming upload/download,
/// integrity checks, authorization, quotas, retention and cleanup.
#[derive(Clone)]
pub struct ArtifactService {
    inner: Arc<Mutex<State>>,
    quotas: Arc<ArtifactQuotas>,
}

impl fmt::Debug for ArtifactService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock_state(&self.inner);
        formatter
            .debug_struct("ArtifactService")
            .field("artifacts", &state.artifacts.len())
            .field("pending", &state.pending.len())
            .field("total_bytes", &state.total_bytes)
            .finish()
    }
}

impl ArtifactService {
    /// Build a service with default quotas.
    pub fn new() -> Self {
        Self::with_quotas(ArtifactQuotas::default())
    }

    /// Build a service with explicit quotas.
    pub fn with_quotas(quotas: ArtifactQuotas) -> Self {
        Self {
            inner: Arc::new(Mutex::new(State {
                artifacts: BTreeMap::new(),
                pending: BTreeMap::new(),
                total_bytes: 0,
                next_id: 1,
            })),
            quotas: Arc::new(quotas),
        }
    }

    /// The effective quotas.
    pub fn quotas(&self) -> &ArtifactQuotas {
        &self.quotas
    }

    fn allocate_id(state: &mut State) -> ArtifactId {
        let id = ArtifactId::new(format!("artifact-{}", state.next_id));
        state.next_id = state.next_id.saturating_add(1);
        id
    }

    /// Begin a resumable streaming upload.
    pub fn begin_upload(
        &self,
        meta: ArtifactUploadMeta,
        context: &InvocationContext,
    ) -> Result<ArtifactUpload, ArtifactError> {
        validate_media_type(&meta.media_type)?;
        if let Some(format) = &meta.format
            && (format.is_empty()
                || format.len() > 64
                || format.contains('/')
                || format.contains('\\'))
        {
            return Err(ArtifactError::Invalid {
                message: "artifact format must be 1..=64 plain characters".to_string(),
            });
        }
        if let Some(allowed) = &self.quotas.allowed_media_types
            && !allowed.iter().any(|item| item == &meta.media_type)
        {
            return Err(ArtifactError::MimeMismatch {
                declared: meta.media_type.clone(),
                detected: format!("not in allowed set ({})", allowed.join(", ")),
            });
        }
        let now = crate::transport::unix_ms();
        let expires_at_ms = meta.expires_at_ms.or_else(|| {
            self.quotas
                .default_retention_ms
                .map(|window| now.saturating_add(window))
        });
        if expires_at_ms.is_some_and(|expires| expires <= now) {
            return Err(ArtifactError::Expired);
        }
        let mut state = lock_state(&self.inner);
        if state.pending.len() >= self.quotas.max_pending_uploads {
            return Err(ArtifactError::QuotaExceeded {
                resource: "max_pending_uploads",
            });
        }
        let id = Self::allocate_id(&mut state);
        state.pending.insert(
            id.clone(),
            PendingUpload {
                id: id.clone(),
                workspace: context.workspace.clone(),
                principal: context.principal.clone(),
                invocation: context.invocation.clone(),
                meta,
                bytes: Vec::new(),
                expires_at_ms,
            },
        );
        Ok(ArtifactUpload {
            service: self.clone(),
            id,
            workspace: context.workspace.clone(),
            principal: context.principal.clone(),
            offset: 0,
            finished: false,
        })
    }

    /// Resume a pending upload at its current offset.
    pub fn resume_upload(
        &self,
        id: &ArtifactId,
        context: &InvocationContext,
    ) -> Result<ArtifactUpload, ArtifactError> {
        let state = lock_state(&self.inner);
        let pending = state
            .pending
            .get(id)
            .ok_or_else(|| ArtifactError::NotFound(id.clone()))?;
        if pending.workspace != context.workspace || pending.principal != context.principal {
            return Err(ArtifactError::Unauthorized {
                reason: "the upload belongs to another caller".to_string(),
            });
        }
        let offset = pending.bytes.len() as u64;
        Ok(ArtifactUpload {
            service: self.clone(),
            id: id.clone(),
            workspace: context.workspace.clone(),
            principal: context.principal.clone(),
            offset,
            finished: false,
        })
    }

    /// Upload bytes in one call through the streaming path.
    pub fn put_bytes(
        &self,
        meta: ArtifactUploadMeta,
        bytes: &[u8],
        context: &InvocationContext,
    ) -> Result<ArtifactRef, ArtifactError> {
        let mut upload = self.begin_upload(meta, context)?;
        upload.append(bytes)?;
        upload.finish()
    }

    /// Open an authorized streaming download.
    pub fn open_download(
        &self,
        id: &ArtifactId,
        context: &InvocationContext,
    ) -> Result<ArtifactDownload, ArtifactError> {
        let state = lock_state(&self.inner);
        let record = state
            .artifacts
            .get(id)
            .ok_or_else(|| ArtifactError::NotFound(id.clone()))?;
        authorize(
            record,
            &context.workspace,
            &context.principal,
            crate::transport::unix_ms(),
        )?;
        Ok(ArtifactDownload {
            service: self.clone(),
            id: id.clone(),
            workspace: context.workspace.clone(),
            principal: context.principal.clone(),
            offset: 0,
            verified: false,
        })
    }

    /// Read one artifact completely and verify its digest.
    pub fn read_bytes(
        &self,
        id: &ArtifactId,
        context: &InvocationContext,
    ) -> Result<Vec<u8>, ArtifactError> {
        let mut download = self.open_download(id, context)?;
        download.read_all()
    }

    /// Read one bounded chunk for an explicitly granted remote node.
    ///
    /// Authorization is rechecked on every chunk against the per-artifact
    /// node grant, revocation and expiry.
    pub fn remote_chunk(
        &self,
        id: &ArtifactId,
        node: &NodeId,
        offset: u64,
        max_bytes: usize,
        now_ms: u64,
    ) -> Result<(Vec<u8>, bool, ArtifactRef), ArtifactError> {
        if max_bytes == 0 || max_bytes > MAX_ARTIFACT_TRANSFER_CHUNK {
            return Err(ArtifactError::Invalid {
                message: format!(
                    "remote artifact chunk must be 1..={MAX_ARTIFACT_TRANSFER_CHUNK} bytes"
                ),
            });
        }
        let state = lock_state(&self.inner);
        let record = state
            .artifacts
            .get(id)
            .ok_or_else(|| ArtifactError::NotFound(id.clone()))?;
        if record.revoked {
            return Err(ArtifactError::Revoked);
        }
        if record.reference.is_expired(now_ms) {
            return Err(ArtifactError::Expired);
        }
        match record.remote_grants.get(node) {
            Some(expires) if *expires > now_ms => {}
            Some(_) => return Err(ArtifactError::Expired),
            None => {
                return Err(ArtifactError::Unauthorized {
                    reason: "the remote peer holds no artifact grant".to_string(),
                });
            }
        }
        let offset = usize::try_from(offset).map_err(|_| ArtifactError::Invalid {
            message: "artifact offset does not fit this host".to_string(),
        })?;
        if offset > record.bytes.len() {
            return Err(ArtifactError::Invalid {
                message: "artifact offset is past the end of the artifact".to_string(),
            });
        }
        let end = (offset + max_bytes).min(record.bytes.len());
        let done = end >= record.bytes.len();
        Ok((
            record.bytes[offset..end].to_vec(),
            done,
            record.reference.clone(),
        ))
    }

    /// Read one bounded chunk for a local authorized caller.
    pub fn read_chunk(
        &self,
        id: &ArtifactId,
        context: &InvocationContext,
        offset: u64,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, bool), ArtifactError> {
        if max_bytes == 0 || max_bytes > MAX_ARTIFACT_TRANSFER_CHUNK {
            return Err(ArtifactError::Invalid {
                message: format!("artifact chunk must be 1..={MAX_ARTIFACT_TRANSFER_CHUNK} bytes"),
            });
        }
        let now = crate::transport::unix_ms();
        let state = lock_state(&self.inner);
        let record = state
            .artifacts
            .get(id)
            .ok_or_else(|| ArtifactError::NotFound(id.clone()))?;
        authorize(record, &context.workspace, &context.principal, now)?;
        let offset = usize::try_from(offset).map_err(|_| ArtifactError::Invalid {
            message: "artifact offset does not fit this host".to_string(),
        })?;
        if offset > record.bytes.len() {
            return Err(ArtifactError::Invalid {
                message: "artifact offset is past the end of the artifact".to_string(),
            });
        }
        let end = (offset + max_bytes).min(record.bytes.len());
        Ok((
            record.bytes[offset..end].to_vec(),
            end >= record.bytes.len(),
        ))
    }

    /// Authorized metadata lookup.
    pub fn metadata(
        &self,
        id: &ArtifactId,
        context: &InvocationContext,
    ) -> Result<ArtifactRef, ArtifactError> {
        let now = crate::transport::unix_ms();
        let state = lock_state(&self.inner);
        let record = state
            .artifacts
            .get(id)
            .ok_or_else(|| ArtifactError::NotFound(id.clone()))?;
        authorize(record, &context.workspace, &context.principal, now)?;
        Ok(record.reference.clone())
    }

    /// Revoke one artifact owned by the caller's workspace.
    pub fn revoke(
        &self,
        id: &ArtifactId,
        context: &InvocationContext,
    ) -> Result<(), ArtifactError> {
        let mut state = lock_state(&self.inner);
        let record = state
            .artifacts
            .get_mut(id)
            .ok_or_else(|| ArtifactError::NotFound(id.clone()))?;
        if record.workspace != context.workspace {
            return Err(ArtifactError::Unauthorized {
                reason: "only the owning workspace may revoke an artifact".to_string(),
            });
        }
        record.revoked = true;
        record.bytes.clear();
        Ok(())
    }

    /// Grant one remote node scoped read access until the given time.
    pub fn grant_remote(
        &self,
        id: &ArtifactId,
        node: NodeId,
        expires_at_ms: u64,
        context: &InvocationContext,
    ) -> Result<(), ArtifactError> {
        let mut state = lock_state(&self.inner);
        let record = state
            .artifacts
            .get_mut(id)
            .ok_or_else(|| ArtifactError::NotFound(id.clone()))?;
        if record.workspace != context.workspace {
            return Err(ArtifactError::Unauthorized {
                reason: "only the owning workspace may grant artifact access".to_string(),
            });
        }
        record.remote_grants.insert(node, expires_at_ms);
        Ok(())
    }

    /// Remove expired artifacts and pending uploads, returning removed refs.
    pub fn sweep_expired(&self, now_ms: u64) -> Vec<ArtifactRef> {
        let mut state = lock_state(&self.inner);
        let pending: Vec<ArtifactId> = state
            .pending
            .iter()
            .filter(|(_, upload)| {
                upload
                    .expires_at_ms
                    .is_some_and(|expires| expires <= now_ms)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in pending {
            state.pending.remove(&id);
        }
        let expired: Vec<ArtifactId> = state
            .artifacts
            .iter()
            .filter(|(_, record)| record.reference.is_expired(now_ms))
            .map(|(id, _)| id.clone())
            .collect();
        let mut removed = Vec::with_capacity(expired.len());
        for id in expired {
            if let Some(record) = state.artifacts.remove(&id) {
                state.total_bytes = state.total_bytes.saturating_sub(record.bytes.len() as u64);
                removed.push(record.reference);
            }
        }
        removed
    }

    /// Number of retained artifacts and total bytes.
    pub fn usage(&self) -> (usize, u64) {
        let state = lock_state(&self.inner);
        (state.artifacts.len(), state.total_bytes)
    }

    /// Refuse an inline content payload larger than the configured inline limit.
    pub fn check_inline_size(&self, inline_bytes: usize) -> Result<(), ArtifactError> {
        if inline_bytes as u64 > self.quotas.max_inline_bytes {
            return Err(ArtifactError::QuotaExceeded {
                resource: "max_inline_bytes",
            });
        }
        Ok(())
    }

    /// Refuse an output that exceeds the inline limit without using ArtifactRef.
    pub fn validate_output(&self, output: &CapabilityOutput) -> Result<(), ArtifactError> {
        use crate::provider::CapabilityContent;
        for content in &output.content {
            let inline = match content {
                CapabilityContent::Text { text } => text.len(),
                CapabilityContent::Json { value } => serde_json::to_vec(value)
                    .map(|bytes| bytes.len())
                    .unwrap_or(usize::MAX),
                CapabilityContent::File { data, .. } | CapabilityContent::Image { data, .. } => {
                    data.len()
                }
                CapabilityContent::Artifact { .. } => continue,
            };
            self.check_inline_size(inline)?;
        }
        Ok(())
    }
}

impl Default for ArtifactService {
    fn default() -> Self {
        Self::new()
    }
}

/// A streaming, resumable upload handle.
pub struct ArtifactUpload {
    service: ArtifactService,
    id: ArtifactId,
    workspace: WorkspaceId,
    principal: Principal,
    offset: u64,
    finished: bool,
}

impl ArtifactUpload {
    /// The upload's opaque id.
    pub fn id(&self) -> &ArtifactId {
        &self.id
    }

    /// Bytes accepted so far.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Append one bounded chunk.
    pub fn append(&mut self, chunk: &[u8]) -> Result<u64, ArtifactError> {
        if self.finished {
            return Err(ArtifactError::Invalid {
                message: "the upload is already finished".to_string(),
            });
        }
        let mut state = lock_state(&self.service.inner);
        let pending = state
            .pending
            .get_mut(&self.id)
            .ok_or_else(|| ArtifactError::NotFound(self.id.clone()))?;
        if pending.workspace != self.workspace || pending.principal != self.principal {
            return Err(ArtifactError::Unauthorized {
                reason: "the upload belongs to another caller".to_string(),
            });
        }
        if pending.bytes.len() as u64 != self.offset {
            return Err(ArtifactError::Invalid {
                message: format!(
                    "upload offset {} does not match the host cursor {}",
                    self.offset,
                    pending.bytes.len()
                ),
            });
        }
        let next = (pending.bytes.len() as u64)
            .checked_add(chunk.len() as u64)
            .ok_or(ArtifactError::QuotaExceeded {
                resource: "max_bytes_per_artifact",
            })?;
        if next > self.service.quotas.max_bytes_per_artifact {
            return Err(ArtifactError::QuotaExceeded {
                resource: "max_bytes_per_artifact",
            });
        }
        pending.bytes.extend_from_slice(chunk);
        self.offset = next;
        Ok(self.offset)
    }

    /// Finish the upload: validate MIME, quota, integrity and build the reference.
    pub fn finish(mut self) -> Result<ArtifactRef, ArtifactError> {
        self.finished = true;
        let now = crate::transport::unix_ms();
        let mut state = lock_state(&self.service.inner);
        let pending = state
            .pending
            .get(&self.id)
            .cloned()
            .ok_or_else(|| ArtifactError::NotFound(self.id.clone()))?;
        if pending.workspace != self.workspace || pending.principal != self.principal {
            return Err(ArtifactError::Unauthorized {
                reason: "the upload belongs to another caller".to_string(),
            });
        }
        if pending.expires_at_ms.is_some_and(|expires| expires <= now) {
            state.pending.remove(&self.id);
            return Err(ArtifactError::Expired);
        }
        let detected = detect_media_type(&pending.bytes);
        check_media_match(&pending.meta.media_type, &detected)?;
        if state.artifacts.len() >= self.service.quotas.max_artifacts {
            return Err(ArtifactError::QuotaExceeded {
                resource: "max_artifacts",
            });
        }
        let size = pending.bytes.len() as u64;
        if state.total_bytes.saturating_add(size) > self.service.quotas.max_total_bytes {
            return Err(ArtifactError::QuotaExceeded {
                resource: "max_total_bytes",
            });
        }
        let digest = ArtifactDigest::new(DigestAlgorithm::Sha256, sha256_hex(&pending.bytes));
        let mut reference = ArtifactRef::new(pending.id.clone(), pending.meta.media_type.clone())
            .with_size(size)
            .with_digest(digest)
            .with_custody(ArtifactCustody {
                node: None,
                opaque: format!("local:{}", pending.id),
            });
        if let Some(format) = pending.meta.format.clone() {
            reference = reference.with_format(format);
        }
        if let Some(name) = pending.meta.display_name.clone() {
            reference = reference.with_display_name(name);
        }
        if let Some(expires) = pending.expires_at_ms {
            reference = reference.with_expiry(expires);
        }
        if reference.created_at_ms.is_none() {
            reference.created_at_ms = Some(now);
        }
        let provenance = pending
            .meta
            .provenance
            .clone()
            .unwrap_or_else(|| ArtifactProvenance {
                provider: None,
                invocation: Some(pending.invocation.clone()),
                inputs: Vec::new(),
            });
        reference = reference.with_provenance(provenance);
        state.pending.remove(&self.id);
        state.total_bytes = state.total_bytes.saturating_add(size);
        state.artifacts.insert(
            self.id.clone(),
            StoredArtifact {
                reference: reference.clone(),
                bytes: pending.bytes,
                workspace: self.workspace.clone(),
                revoked: false,
                remote_grants: BTreeMap::new(),
            },
        );
        Ok(reference)
    }
}

/// An authorized streaming download handle.
pub struct ArtifactDownload {
    service: ArtifactService,
    id: ArtifactId,
    workspace: WorkspaceId,
    principal: Principal,
    offset: usize,
    verified: bool,
}

impl ArtifactDownload {
    /// The artifact being downloaded.
    pub fn id(&self) -> &ArtifactId {
        &self.id
    }

    /// Bytes delivered so far.
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Whether the delivered bytes matched the recorded digest.
    pub fn verified(&self) -> bool {
        self.verified
    }

    fn authorize(&self) -> Result<(), ArtifactError> {
        let now = crate::transport::unix_ms();
        let state = lock_state(&self.service.inner);
        let record = state
            .artifacts
            .get(&self.id)
            .ok_or_else(|| ArtifactError::NotFound(self.id.clone()))?;
        authorize(record, &self.workspace, &self.principal, now)
    }

    /// Read the next bounded chunk, rechecking authorization on every read.
    pub fn read_chunk(&mut self, max_bytes: usize) -> Result<Option<Vec<u8>>, ArtifactError> {
        if max_bytes == 0 {
            return Err(ArtifactError::Invalid {
                message: "chunk size must be positive".to_string(),
            });
        }
        self.authorize()?;
        let state = lock_state(&self.service.inner);
        let record = state
            .artifacts
            .get(&self.id)
            .ok_or_else(|| ArtifactError::NotFound(self.id.clone()))?;
        if self.offset >= record.bytes.len() {
            return Ok(None);
        }
        let end = (self.offset + max_bytes).min(record.bytes.len());
        let chunk = record.bytes[self.offset..end].to_vec();
        self.offset = end;
        Ok(Some(chunk))
    }

    /// Read every remaining byte and verify the recorded digest.
    pub fn read_all(&mut self) -> Result<Vec<u8>, ArtifactError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.read_chunk(64 * 1024)? {
            bytes.extend_from_slice(&chunk);
        }
        let expected = {
            self.authorize()?;
            let state = lock_state(&self.service.inner);
            state
                .artifacts
                .get(&self.id)
                .and_then(|record| record.reference.digest.clone())
        };
        if let Some(expected) = expected {
            let actual = sha256_hex(&bytes);
            if actual != expected.value {
                return Err(ArtifactError::Integrity);
            }
        }
        self.verified = true;
        Ok(bytes)
    }
}

fn authorize(
    record: &StoredArtifact,
    workspace: &WorkspaceId,
    principal: &Principal,
    now_ms: u64,
) -> Result<(), ArtifactError> {
    if record.workspace != *workspace {
        return Err(ArtifactError::Unauthorized {
            reason: "the artifact belongs to another workspace".to_string(),
        });
    }
    if record.revoked {
        return Err(ArtifactError::Revoked);
    }
    if record.reference.is_expired(now_ms) {
        return Err(ArtifactError::Expired);
    }
    match principal {
        Principal::Local { .. } => Ok(()),
        Principal::Remote { node } => match record.remote_grants.get(node) {
            Some(expires) if *expires > now_ms => Ok(()),
            Some(_) => Err(ArtifactError::Expired),
            None => Err(ArtifactError::Unauthorized {
                reason: "the remote peer holds no artifact grant".to_string(),
            }),
        },
    }
}

fn lock_state(inner: &Arc<Mutex<State>>) -> MutexGuard<'_, State> {
    inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Validate a media type syntax.
pub fn validate_media_type(media_type: &str) -> Result<(), ArtifactError> {
    let value = media_type.trim();
    if value.is_empty() || value.len() > 127 || value != media_type {
        return Err(ArtifactError::Invalid {
            message: "media type must be 1..=127 trimmed characters".to_string(),
        });
    }
    let (kind, rest) = value
        .split_once('/')
        .ok_or_else(|| ArtifactError::Invalid {
            message: "media type must have type/subtype".to_string(),
        })?;
    let valid_char =
        |character: char| character.is_ascii_alphanumeric() || "!#$&^_.+-".contains(character);
    if kind.is_empty()
        || rest.is_empty()
        || rest.contains('/')
        || !kind.chars().all(valid_char)
        || !rest.chars().all(valid_char)
    {
        return Err(ArtifactError::Invalid {
            message: format!("invalid media type {value:?}"),
        });
    }
    Ok(())
}

/// Detect a media type from bytes, independent of any filename.
pub fn detect_media_type(bytes: &[u8]) -> String {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png".to_string();
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg".to_string();
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif".to_string();
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp".to_string();
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return "audio/wav".to_string();
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if brand == b"M4A " || brand == b"M4B " {
            return "audio/mp4".to_string();
        }
        return "video/mp4".to_string();
    }
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0)
    {
        return "audio/mpeg".to_string();
    }
    if bytes.starts_with(b"%PDF-") {
        return "application/pdf".to_string();
    }
    if bytes.starts_with(b"OggS") {
        return "audio/ogg".to_string();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        let trimmed = text.trim_start();
        if (trimmed.starts_with('{') || trimmed.starts_with('['))
            && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
        {
            return "application/json".to_string();
        }
        if text
            .chars()
            .all(|character| !character.is_control() || character.is_whitespace())
        {
            return "text/plain".to_string();
        }
    }
    "application/octet-stream".to_string()
}

fn check_media_match(declared: &str, detected: &str) -> Result<(), ArtifactError> {
    if declared == detected {
        return Ok(());
    }
    if detected == "application/octet-stream" {
        return Ok(());
    }
    let family_match = |kind: &str| {
        declared
            .split_once('/')
            .is_some_and(|(declared_kind, _)| declared_kind == kind)
            && detected
                .split_once('/')
                .is_some_and(|(detected_kind, _)| detected_kind == kind)
    };
    if detected == "text/plain" && declared.starts_with("text/") {
        return Ok(());
    }
    if detected == "text/plain" && (declared.ends_with("+xml") || declared == "image/svg+xml") {
        return Ok(());
    }
    if detected == "application/json" && declared.ends_with("+json") {
        return Ok(());
    }
    if family_match("image") || family_match("audio") || family_match("video") {
        return Err(ArtifactError::MimeMismatch {
            declared: declared.to_string(),
            detected: detected.to_string(),
        });
    }
    Ok(())
}
