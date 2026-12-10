//! Core agent runtime: tools, skills, hooks, plugins, sessions, and MCP.
#![warn(missing_docs)]

pub mod agent;
pub mod bus;
pub mod capabilities;
pub mod composition;
pub mod error;
pub mod extensions;
pub mod goal;
pub mod jobs;
pub mod mcp;
pub mod memory;
pub mod metrics;
pub mod plugins;
pub mod policy;
pub mod prelude;
pub mod sandbox;
pub mod security;
pub mod session;
pub mod shell_backend;
mod shell_env;
pub mod skills;
pub mod tools;

pub use prelude::*;

/// The capability domain the host composes with: identity, descriptors, and
/// the two-level composition resolver.
pub use capability;

// The prompt corpus is public API: a host composes its persona into the same
// identity and workflow framework the default prompt uses.
pub use agent::prompts;
// The generation-policy seam (issue #466) is host API as well: a host chooses
// the mode, hands the round its facts, and reads the decision record. Exported
// at the root so a host does not have to spell `agent::agent::generation`.
pub use agent::generation;
pub use agent::prompts::{
    DEFAULT_PERSONA, HARNESS_IDENTITY, TOOL_GUIDANCE, WORKFLOW_GUIDANCE, compose_system_prompt,
    guidance_for_tool,
};
