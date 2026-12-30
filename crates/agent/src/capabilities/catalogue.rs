//! Lowering registered tools into the capability catalogue.

use ::capability::{
    CapabilityDescriptor, CapabilityError, CapabilityId, CapabilityKind, Catalogue, FeatureSet,
    InvocationLimits, OutputContract, Permission, ProviderId, Risk, SideEffect, SurfaceName,
    VersionSource, Visibility,
};
use react::tool::ToolMetadata;
use semver::Version;

use crate::tools::ToolRegistry;

/// The contract version a built-in tool is described at until it declares one.
pub fn builtin_contract_version() -> Version {
    Version::new(0, 1, 0)
}

/// The provider every built-in tool belongs to.
pub fn builtin_provider() -> ProviderId {
    ProviderId::builtin()
}

/// Describe every registered tool as one capability catalogue.
pub fn catalogue_from_registry(registry: &ToolRegistry) -> Result<Catalogue, CapabilityError> {
    let mut catalogue = Catalogue::new();
    for name in registry.list() {
        if let Some(tool) = registry.get(&name) {
            catalogue.insert(describe(
                &name,
                tool.description(),
                tool.json_schema(),
                tool.is_cancelable(),
                false,
                tool.metadata(),
            )?)?;
        } else if let Some(tool) = registry.get_async(&name) {
            catalogue.insert(describe(
                &name,
                tool.description(),
                tool.json_schema(),
                tool.is_cancelable(),
                tool.supports_streaming(),
                tool.metadata(),
            )?)?;
        }
    }
    Ok(catalogue)
}

#[allow(clippy::too_many_arguments)]
fn describe(
    name: &str,
    description: String,
    schema: serde_json::Value,
    cancelable: bool,
    streaming: bool,
    metadata: Option<&ToolMetadata>,
) -> Result<CapabilityDescriptor, CapabilityError> {
    let id =
        CapabilityId::new(builtin_provider(), name).map_err(|error| CapabilityError::Invalid {
            message: error.to_string(),
        })?;

    let (version, version_source) = match metadata {
        Some(meta) => match meta.version.as_deref() {
            Some(raw) => {
                let parsed = Version::parse(raw).map_err(|error| CapabilityError::Invalid {
                    message: format!("tool {name} declares version {raw:?}: {error}"),
                })?;
                (parsed, VersionSource::Declared)
            }
            None => (builtin_contract_version(), VersionSource::Unknown),
        },
        None => (builtin_contract_version(), VersionSource::Derived),
    };

    let mut risk = Risk::Medium;
    let mut side_effects = Vec::new();
    let mut permissions = Vec::new();
    let mut limits = InvocationLimits::default();
    if let Some(meta) = metadata {
        if let Some(raw) = meta.risk.as_deref() {
            risk = Risk::parse(raw).ok_or_else(|| CapabilityError::Invalid {
                message: format!("tool {name} declares unknown risk class {raw:?}"),
            })?;
        }
        for raw in &meta.side_effects {
            side_effects.push(
                SideEffect::parse(raw).ok_or_else(|| CapabilityError::Invalid {
                    message: format!("tool {name} declares unknown side effect {raw:?}"),
                })?,
            );
        }
        permissions = meta
            .permissions
            .iter()
            .cloned()
            .map(Permission::new)
            .collect();
        limits.timeout_ms = meta.timeout_ms;
        limits.max_output_bytes = meta.max_output_bytes;
    }

    Ok(
        CapabilityDescriptor::new(id, CapabilityKind::Tool, version, version_source)
            .with_display_name(name)
            .with_description(description)
            .with_input_schema(schema)
            .with_output(OutputContract::json())
            .with_permissions(permissions)
            .with_side_effects(side_effects)
            .with_risk(risk)
            .with_limits(limits)
            .with_supports(FeatureSet {
                streaming,
                cancellation: cancelable,
                progress: streaming,
                jobs: false,
            })
            .with_surface(SurfaceName::new(name))
            .with_visibility(Visibility::Granted),
    )
}
