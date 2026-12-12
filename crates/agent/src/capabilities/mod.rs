//! Bridging the engine's tool registry and the capability model.

mod catalogue;
mod native;
mod shim;

pub use catalogue::{builtin_contract_version, builtin_provider, catalogue_from_registry};
pub use native::NativeToolProvider;
pub use shim::{CapabilityCorrelation, CapabilityTool, ProxySource, ToolFacts, to_tool_error};
