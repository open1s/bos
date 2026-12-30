//! Manifest 2.0 `capability-provider` contribution normalization.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::manifest::validate_relative_path;
use crate::types::ContributionId;

/// The Manifest 2.0 contribution kind for executable capability providers.
pub const CAPABILITY_PROVIDER_KIND: &str = "capability-provider";
/// The only capability provider protocol version this host accepts.
pub const CAPABILITY_PROVIDER_PROTOCOL: &str = "1";
/// Largest descriptor document the host accepts.
pub const MAX_PROVIDER_DESCRIPTOR_BYTES: usize = 512 * 1024;
/// Most capabilities one provider contribution may expose.
pub const MAX_PROVIDER_CAPABILITIES: usize = 256;

/// One activation scope in a host/workspace/session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExtensionInstanceId(String);

impl ExtensionInstanceId {
    /// Build an extension instance identity.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The identity as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Exact owner token for one contribution: instance plus generation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContributionOwner {
    /// The activation scope that owns the contribution.
    pub instance: ExtensionInstanceId,
    /// The exact generation that produced it.
    pub generation: crate::generation::GenerationId,
}

impl ContributionOwner {
    /// Build an owner token.
    pub fn new(instance: ExtensionInstanceId, generation: crate::generation::GenerationId) -> Self {
        Self {
            instance,
            generation,
        }
    }
}

/// One validated `capability-provider` contribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityProviderContribution {
    /// Provider identity inside the owning extension.
    pub id: ContributionId,
    /// Package-relative path to the provider descriptor JSON.
    pub descriptor: String,
    /// Runtime-exposed handler id bound to this descriptor.
    pub handler: String,
    /// Capability provider protocol version.
    #[serde(default = "default_protocol")]
    pub protocol: String,
}

fn default_protocol() -> String {
    CAPABILITY_PROVIDER_PROTOCOL.to_string()
}

impl CapabilityProviderContribution {
    /// Build and validate one contribution.
    pub fn new(
        id: ContributionId,
        descriptor: impl Into<String>,
        handler: impl Into<String>,
    ) -> Result<Self, String> {
        let contribution = Self {
            id,
            descriptor: descriptor.into(),
            handler: handler.into(),
            protocol: CAPABILITY_PROVIDER_PROTOCOL.to_string(),
        };
        contribution.validate()?;
        Ok(contribution)
    }

    /// Parse the opaque Manifest 2.0 payload for one contribution id.
    pub fn parse_payload(id: ContributionId, payload: &toml::Value) -> Result<Self, String> {
        let table = payload
            .as_table()
            .ok_or_else(|| "capability-provider payload must be a table".to_string())?;
        for key in table.keys() {
            if !matches!(key.as_str(), "descriptor" | "handler" | "protocol") {
                return Err(format!(
                    "capability-provider payload has unknown field {key:?}"
                ));
            }
        }
        let descriptor = table
            .get("descriptor")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| "capability-provider payload requires a descriptor path".to_string())?;
        let handler = table
            .get("handler")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| "capability-provider payload requires a handler id".to_string())?;
        let protocol = table
            .get("protocol")
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| "capability-provider protocol must be a string".to_string())
            })
            .transpose()?
            .unwrap_or(CAPABILITY_PROVIDER_PROTOCOL);
        let contribution = Self {
            id,
            descriptor: descriptor.to_string(),
            handler: handler.to_string(),
            protocol: protocol.to_string(),
        };
        contribution.validate()?;
        Ok(contribution)
    }

    /// Serialize back to the Manifest 2.0 opaque payload.
    pub fn to_payload(&self) -> toml::Value {
        let mut table = toml::map::Map::new();
        table.insert(
            "descriptor".to_string(),
            toml::Value::String(self.descriptor.clone()),
        );
        table.insert(
            "handler".to_string(),
            toml::Value::String(self.handler.clone()),
        );
        table.insert(
            "protocol".to_string(),
            toml::Value::String(self.protocol.clone()),
        );
        toml::Value::Table(table)
    }

    /// Validate the descriptor path, handler id and protocol version.
    pub fn validate(&self) -> Result<(), String> {
        let path = validate_relative_path(&self.descriptor)?;
        if self.descriptor.len() > 256 {
            return Err("capability-provider descriptor path is too long".to_string());
        }
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            return Err("capability-provider descriptor must name a .json file".to_string());
        }
        if self.handler.is_empty()
            || self.handler.len() > 64
            || !self.handler.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
            })
        {
            return Err(
                "capability-provider handler must be 1..=64 identifier characters".to_string(),
            );
        }
        if self.protocol != CAPABILITY_PROVIDER_PROTOCOL {
            return Err(format!(
                "unsupported capability-provider protocol {:?}; this host speaks {CAPABILITY_PROVIDER_PROTOCOL}",
                self.protocol
            ));
        }
        Ok(())
    }

    /// The validated package-relative descriptor path.
    pub fn descriptor_path(&self) -> Result<PathBuf, String> {
        validate_relative_path(&self.descriptor)
    }
}

/// Contribution kinds a standard Manifest 2.0 document may declare.
pub const KNOWN_CONTRIBUTION_KINDS: &[&str] = &[
    "tool",
    "command",
    "panel",
    "prompt",
    "context",
    "skill",
    "workflow",
    "language",
    "integration",
    "model-provider",
    "agent-provider",
    "theme",
    "preset",
    "event.subscribe",
    "event.publish",
    "hook",
    CAPABILITY_PROVIDER_KIND,
];

/// Whether a contribution kind is recognized by this host.
pub fn is_known_contribution_kind(kind: &str) -> bool {
    KNOWN_CONTRIBUTION_KINDS.contains(&kind)
}

/// Validate the bounded top-level shape of a provider descriptor document
/// before activation. Full capability-schema validation happens in the host
/// adapter with the shared `CapabilityDescriptor` type.
pub fn validate_provider_descriptor_document(
    raw: &str,
    expected_provider: &str,
) -> Result<(), String> {
    if raw.len() > MAX_PROVIDER_DESCRIPTOR_BYTES {
        return Err(format!(
            "provider descriptor is {} bytes; limit is {MAX_PROVIDER_DESCRIPTOR_BYTES}",
            raw.len()
        ));
    }
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|error| format!("provider descriptor is not JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "provider descriptor must be a JSON object".to_string())?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "provider" | "display_name" | "description" | "capabilities"
        ) {
            return Err(format!("provider descriptor has unknown field {key:?}"));
        }
    }
    if let Some(provider) = object.get("provider") {
        let provider = provider
            .as_str()
            .ok_or_else(|| "provider descriptor provider must be a string".to_string())?;
        if provider != expected_provider {
            return Err(format!(
                "provider descriptor names provider {provider:?}, not {expected_provider:?}"
            ));
        }
    }
    for field in ["display_name", "description"] {
        if let Some(value) = object.get(field)
            && (!value.is_string() || value.as_str().is_some_and(|text| text.len() > 4096))
        {
            return Err(format!(
                "provider descriptor {field} must be a string of at most 4096 bytes"
            ));
        }
    }
    let capabilities = object
        .get("capabilities")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "provider descriptor requires a capabilities array".to_string())?;
    if capabilities.is_empty() || capabilities.len() > MAX_PROVIDER_CAPABILITIES {
        return Err(format!(
            "provider descriptor must declare 1..={MAX_PROVIDER_CAPABILITIES} capabilities"
        ));
    }
    let mut names = std::collections::BTreeSet::new();
    for capability in capabilities {
        let entry = capability
            .as_object()
            .ok_or_else(|| "every provider capability must be a JSON object".to_string())?;
        let id = entry
            .get("id")
            .ok_or_else(|| "every provider capability requires an id".to_string())?;
        let name = match id {
            serde_json::Value::String(name) => name.as_str(),
            serde_json::Value::Object(object) => object
                .get("name")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "capability id object requires a name".to_string())?,
            _ => {
                return Err("capability id must be a provider/name string or id object".to_string());
            }
        };
        if name.is_empty() || name.len() > 128 || name.contains('/') {
            return Err(format!("invalid provider capability name {name:?}"));
        }
        if !names.insert(name.to_string()) {
            return Err(format!("duplicate provider capability name {name:?}"));
        }
    }
    Ok(())
}
