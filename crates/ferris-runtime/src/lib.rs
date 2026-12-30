#![warn(missing_docs)]
//! Standard runtimes provided by the BOS extension framework.

pub mod adapter;
pub mod bridge;
pub mod builtin;
pub mod contract;
#[cfg(all(feature = "extism", feature = "wasm", feature = "cordis"))]
pub mod factory;
pub use contract::*;
#[cfg(feature = "cordis")]
pub mod cordis;
#[cfg(feature = "declarative")]
pub mod declarative;
pub mod editor;
#[cfg(feature = "extism")]
pub mod extism;
pub mod hook;
pub mod hooks;
#[cfg(feature = "mcp")]
pub mod mcp;
#[cfg(feature = "process")]
pub mod process;
pub mod quick_input;
mod resolve;
pub mod surface_runtime;
#[cfg(unix)]
pub mod vscode;
pub mod webview;
#[cfg(all(test, windows))]
mod windows_job;

#[cfg(feature = "wasm")]
#[allow(missing_docs)] // bindgen generates the WIT world types.
pub mod wasm;
#[cfg(feature = "workflow")]
pub mod workflow;

use std::collections::BTreeMap;

use ferris_core::{ExtError, RuntimeKindSpec};

/// Whether this host can run a VS Code extension package: the runtime is
/// Unix-only and needs an installed VS Code extension host.
pub fn vscode_host_available() -> bool {
    #[cfg(unix)]
    {
        vscode::host_available()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Runtime kinds compiled into this crate with default features.
pub const STANDARD_KINDS: &[&str] = &["builtin", "declarative", "process"];

/// Optional runtime kinds behind feature flags.
pub const OPTIONAL_KINDS: &[&str] = &["wasm", "extism", "mcp", "cordis"];

/// Host-owned registry of runtime kind constructors.
#[derive(Default)]
pub struct RuntimeCatalog {
    specs: BTreeMap<String, RuntimeKindSpec>,
}

impl RuntimeCatalog {
    /// Create an empty catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register one runtime kind.
    pub fn register(&mut self, spec: RuntimeKindSpec) {
        self.specs.insert(spec.kind.clone(), spec);
    }

    /// Look up one runtime kind.
    pub fn get(&self, kind: &str) -> Option<&RuntimeKindSpec> {
        self.specs.get(kind)
    }

    /// Whether the kind is registered.
    pub fn contains(&self, kind: &str) -> bool {
        self.specs.contains_key(kind)
    }

    /// Registered kind ids.
    pub fn kinds(&self) -> Vec<&str> {
        self.specs.keys().map(String::as_str).collect()
    }

    /// Build one runtime, or a named refusal.
    pub fn create(
        &self,
        kind: &str,
        root: &std::path::Path,
    ) -> Result<std::sync::Arc<dyn ferris_core::Runtime>, ExtError> {
        let spec = self.get(kind).ok_or_else(|| ExtError {
            code: ferris_core::ErrorCode::Runtime,
            message: format!("runtime kind {kind} is not registered"),
            details: serde_json::Value::Null,
        })?;
        (spec.create)(&root.to_path_buf())
    }
}
