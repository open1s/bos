//! Tool trait, registry, and JSON-schema descriptors.

/// Admission control for the tool definitions one request advertises.
pub mod admission;
/// OpenAI-style JSON-schema descriptors for tools.
pub mod descriptor;
/// The canonical tool error type.
pub mod error;
/// Static metadata a tool declares about its capability contract.
pub mod metadata;
/// Tool traits and the in-memory registry.
pub mod registry;
/// The shared result envelope every tool result is rendered through.
pub mod result;

pub use admission::{
    AGED_TOOL_IDLE_TURNS, Admission, AdmissionPolicy, DEFAULT_DISCOVERY_RESERVE, DISCOVERY_TOOL,
    WithheldReason, WithheldTool, admit, aged_by_idleness, discovered_tool_names,
};
pub use descriptor::{ToolDefinition, ToolFunction, ToolParameterProperty, ToolParameters};
pub use error::{ToolError, ToolErrorCode};
pub use metadata::ToolMetadata;
pub use registry::{FnTool, Tool, ToolRegistry};
pub use result::{ToolContinuation, ToolErrorInfo, ToolResult, ToolStatus};

use serde_json::Value;

/// Argument key the ReAct engine injects to bind a call to its model-facing
/// call id. It is framework metadata, not a tool argument: tools may read it,
/// but validators, session history, and outbound MCP payloads must not treat
/// it as model-supplied input.
pub const CALL_ID_ARG: &str = "__call_id__";

/// Whether an argument key belongs to the framework metadata channel.
pub fn is_framework_metadata_key(key: &str) -> bool {
    key == CALL_ID_ARG
}

/// Drop framework metadata keys from an argument object in place.
pub fn strip_framework_metadata(args: &mut Value) {
    if let Some(map) = args.as_object_mut() {
        map.retain(|key, _| !is_framework_metadata_key(key));
    }
}

/// A copy of `args` with framework metadata keys removed.
pub fn without_framework_metadata(mut args: Value) -> Value {
    strip_framework_metadata(&mut args);
    args
}
