//! The manifest: the one file every package must ship, parsed strictly and
//! validated semantically before any code runs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::capability::Capability;
use crate::types::{
    ContributionId, ContributionKind, ExtensionError, ExtensionId, MANIFEST_SCHEMA_VERSION,
    Requirement, RuntimeKind, StartupPolicy, TrustLevel, ValidationReport, extension_api_version,
    host_version,
};

/// Hook points the manifest validator accepts.
pub const HOOK_POINTS: [&str; 8] = [
    "model.request",
    "model.response",
    "tool.before",
    "tool.after",
    "http.exchange",
    "turn.start",
    "turn.end",
    "skill.load",
];

/// The manifest file name inside a package.
pub const MANIFEST_FILE: &str = "extension.toml";

/// The largest package manifest this host will read.
pub const MAX_MANIFEST_BYTES: u64 = 256 * 1024;

/// Hard host ceilings a manifest cannot raise.
pub const HARD_MAX_MEMORY_MB: u64 = 4096;
/// Hard host ceiling for one extension call.
pub const HARD_MAX_EXECUTION_MS: u64 = 600_000;
/// Hard host ceiling for concurrent calls.
pub const HARD_MAX_CONCURRENT_CALLS: u32 = 64;
/// Hard host ceiling for one result or event payload.
pub const HARD_MAX_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;
/// Hard host ceiling for a WASM table's element count.
pub const HARD_MAX_TABLE_ELEMENTS: u64 = 16_777_216;

/// The package identity block.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// Globally unique reverse-domain id.
    pub id: ExtensionId,
    /// Human-readable name.
    pub name: String,
    /// Semantic version.
    pub version: Version,
    /// One-paragraph description.
    pub description: String,
    /// Package authors.
    #[serde(default)]
    pub authors: Vec<String>,
    /// SPDX licence expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Source repository URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Project homepage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
}

/// The compatibility ranges a package declares.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compatibility {
    /// BSH versions this package supports.
    pub bsh: Requirement,
    /// Extension API generations this package uses.
    pub extension_api: Requirement,
    /// Declarative UI schema generation, when the package contributes UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_api: Option<Requirement>,
}

/// The runtime block.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSpec {
    /// Which runtime executes the package.
    pub kind: RuntimeKind,
    /// Package-relative entry point, or a built-in id. Required by process and
    /// wasm runtimes, forbidden by the declarative runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    /// Extra process arguments. Ignored by non-process runtimes.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables. The host never forwards its own.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// When the host activates the package.
    #[serde(default)]
    pub startup: StartupPolicy,
    /// Wire protocol name. Process packages use "jsonrpc-2.0".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
}

/// The capability request block.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesSpec {
    /// Capabilities the package needs to activate.
    #[serde(default)]
    pub required: Vec<Capability>,
    /// Capabilities a call may use when the host grants them.
    #[serde(default)]
    pub optional: Vec<Capability>,
}

/// The contribution declaration block.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributesSpec {
    /// Agent-callable tools.
    #[serde(default)]
    pub tools: Vec<ContributionId>,
    /// Host commands.
    #[serde(default)]
    pub commands: Vec<ContributionId>,
    /// Host-managed panels.
    #[serde(default)]
    pub panels: Vec<ContributionId>,
    /// Prompt fragments.
    #[serde(default)]
    pub prompts: Vec<ContributionId>,
    /// Scoped context providers.
    #[serde(default)]
    pub contexts: Vec<ContributionId>,
    /// SKILL.md skill directories under skills/.
    #[serde(default)]
    pub skills: Vec<ContributionId>,
    /// Reusable workflows.
    #[serde(default)]
    pub workflows: Vec<ContributionId>,
    /// Language service descriptors `languages/<id>.json`.
    #[serde(default)]
    pub languages: Vec<ContributionId>,
    /// External-system integration descriptors `integrations/<id>.json`.
    #[serde(default)]
    pub integrations: Vec<ContributionId>,
    /// Model provider descriptors `providers/models/<id>.json`.
    #[serde(default)]
    pub model_providers: Vec<ContributionId>,
    /// Executable capability provider contributions normalized from Manifest 2.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capability_providers: Vec<crate::provider::CapabilityProviderContribution>,
    /// Agent role descriptors `providers/agents/<id>.json`.
    #[serde(default)]
    pub agent_providers: Vec<ContributionId>,
    /// Visual themes.
    #[serde(default)]
    pub themes: Vec<ContributionId>,
    /// Agent/module presets.
    #[serde(default)]
    pub presets: Vec<ContributionId>,
    /// Event topics the package subscribes to.
    #[serde(default)]
    pub events: Vec<String>,
    /// Event topics the package publishes.
    #[serde(default)]
    pub publishes: Vec<String>,
    /// Observe hook points this package attaches to.
    #[serde(default)]
    pub hooks: Vec<String>,
}

/// The configuration block.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigurationSpec {
    /// Package-relative JSON Schema for the package's configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Default configuration values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<toml::Value>,
}

/// The resource request block, subject to host ceilings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcesSpec {
    /// Memory ceiling in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_mb: Option<u64>,
    /// One-call wall-clock ceiling in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_execution_ms: Option<u64>,
    /// Concurrent-call ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_calls: Option<u32>,
    /// One-result output ceiling in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<u64>,
    /// WASM table element ceiling. A table can grow without touching linear
    /// memory, so it needs its own manifest-backed budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_table_elements: Option<u64>,
}

impl ResourcesSpec {
    /// Effective memory ceiling.
    pub fn memory_mb(&self) -> u64 {
        self.max_memory_mb.unwrap_or(256)
    }

    /// Effective one-call wall-clock ceiling.
    pub fn execution_ms(&self) -> u64 {
        self.max_execution_ms.unwrap_or(30_000)
    }

    /// Effective concurrency ceiling.
    pub fn concurrent_calls(&self) -> u32 {
        self.max_concurrent_calls.unwrap_or(4)
    }

    /// Effective result ceiling.
    pub fn output_bytes(&self) -> u64 {
        self.max_output_bytes.unwrap_or(1024 * 1024)
    }

    /// Effective WASM table element ceiling.
    pub fn table_elements(&self) -> u64 {
        self.max_table_elements
            .unwrap_or_else(|| self.memory_mb().saturating_mul(128).max(1024))
    }
}

/// Visibility boundary for a declared extension service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceScope {
    /// Visible to every extension in the host.
    Host,
    /// Visible to extensions in the same workspace.
    Workspace,
    /// Visible to extensions in the same session.
    Session,
    /// Private to the declaring extension; never visible cross-extension.
    Extension,
}

/// A service contract published by this extension.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceProvideSpec {
    /// Stable service name, e.g. `com.example.search`.
    pub name: String,
    /// Stable interface identifier, e.g. `com.example.search-api`.
    pub contract: String,
    /// Provider's concrete semantic version.
    pub version: Version,
    /// Visibility boundary. Required to avoid accidental global exposure.
    pub scope: ServiceScope,
    /// Capabilities a consumer must hold to acquire this service. Empty means
    /// the declaration alone is sufficient.
    #[serde(default)]
    pub capabilities: Vec<Capability>,
}

/// A service contract consumed by this extension.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceRequireSpec {
    /// Stable service name.
    pub name: String,
    /// Stable interface identifier.
    pub contract: String,
    /// Accepted provider versions.
    pub version: Requirement,
    /// Visibility boundary required by this consumer.
    pub scope: ServiceScope,
    /// Missing providers do not block activation when true.
    #[serde(default)]
    pub optional: bool,
}

/// Services exposed and consumed by an extension.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicesSpec {
    /// Services this extension publishes.
    #[serde(default)]
    pub provides: Vec<ServiceProvideSpec>,
    /// Services this extension consumes.
    #[serde(default)]
    pub requires: Vec<ServiceRequireSpec>,
}

/// A complete package manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Manifest schema generation. This host reads "1.0".
    pub schema_version: String,
    /// Identity block.
    pub extension: Identity,
    /// Compatibility block.
    pub compatibility: Compatibility,
    /// Runtime block.
    pub runtime: RuntimeSpec,
    /// Capability request block.
    #[serde(default)]
    pub capabilities: CapabilitiesSpec,
    /// Contribution declaration block.
    #[serde(default)]
    pub contributes: ContributesSpec,
    /// Configuration block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration: Option<ConfigurationSpec>,
    /// Resource block.
    #[serde(default)]
    pub resources: ResourcesSpec,
    /// Dependency map: extension id -> version range.
    #[serde(default)]
    pub dependencies: BTreeMap<ExtensionId, Requirement>,
    /// Explicit service contracts; omitted in legacy manifests.
    #[serde(default)]
    pub services: ServicesSpec,
}

impl Manifest {
    /// Parse a manifest from text. Syntax errors name the origin path.
    pub fn parse(text: &str, origin: &Path) -> Result<Self, ExtensionError> {
        toml::from_str(text).map_err(|error| ExtensionError::Toml {
            path: origin.to_path_buf(),
            message: error.to_string(),
        })
    }

    /// Read and parse the manifest in `root`.
    pub fn load(root: &Path) -> Result<Self, ExtensionError> {
        let path = root.join(MANIFEST_FILE);
        let metadata = std::fs::metadata(&path).map_err(|source| ExtensionError::Io {
            path: path.clone(),
            source,
        })?;
        if metadata.len() > MAX_MANIFEST_BYTES {
            return Err(ExtensionError::Limit {
                extension: root.display().to_string(),
                message: format!("manifest is larger than {MAX_MANIFEST_BYTES} bytes"),
            });
        }
        let text = std::fs::read_to_string(&path).map_err(|source| ExtensionError::Io {
            path: path.clone(),
            source,
        })?;
        Self::parse(&text, &path)
    }

    /// The extension id.
    pub fn id(&self) -> &ExtensionId {
        &self.extension.id
    }

    /// The package version.
    pub fn version(&self) -> &Version {
        &self.extension.version
    }

    /// Whether this package contributes any declarative file of `kind`.
    pub fn declares(&self, kind: ContributionKind) -> bool {
        !self.contribution_ids(kind).is_empty()
    }

    /// The contribution ids of one kind.
    pub fn contribution_ids(&self, kind: ContributionKind) -> &[ContributionId] {
        match kind {
            ContributionKind::Tool => &self.contributes.tools,
            ContributionKind::Command => &self.contributes.commands,
            ContributionKind::Panel => &self.contributes.panels,
            ContributionKind::Prompt => &self.contributes.prompts,
            ContributionKind::Context => &self.contributes.contexts,
            ContributionKind::Workflow => &self.contributes.workflows,
            ContributionKind::Theme => &self.contributes.themes,
            ContributionKind::Language => &self.contributes.languages,
            ContributionKind::Integration => &self.contributes.integrations,
            ContributionKind::Skill => &self.contributes.skills,
            ContributionKind::ModelProvider => &self.contributes.model_providers,
            ContributionKind::AgentProvider => &self.contributes.agent_providers,
            ContributionKind::Preset => &self.contributes.presets,
        }
    }

    /// Every declared contribution id with its kind.
    pub fn all_contributions(&self) -> Vec<(ContributionKind, &ContributionId)> {
        let kinds = [
            ContributionKind::Tool,
            ContributionKind::Command,
            ContributionKind::Panel,
            ContributionKind::Prompt,
            ContributionKind::Context,
            ContributionKind::Workflow,
            ContributionKind::Theme,
            ContributionKind::Language,
            ContributionKind::Integration,
            ContributionKind::Skill,
            ContributionKind::ModelProvider,
            ContributionKind::AgentProvider,
            ContributionKind::Preset,
        ];
        let mut all = Vec::new();
        for kind in kinds {
            for id in self.contribution_ids(kind) {
                all.push((kind, id));
            }
        }
        all
    }

    /// Validate the manifest against this host. Collects every problem rather
    /// than stopping at the first, because a package author needs the whole
    /// list in one run.
    pub fn validate(&self) -> ValidationReport {
        let mut report = ValidationReport::default();
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            report.error(
                "schema_version",
                format!(
                    "unsupported schema version {:?}; this host reads {:?}",
                    self.schema_version, MANIFEST_SCHEMA_VERSION
                ),
            );
        }
        self.validate_identity(&mut report);
        self.validate_compatibility(&mut report);
        self.validate_runtime(&mut report);
        self.validate_capabilities(&mut report);
        self.validate_contributions(&mut report);
        self.validate_configuration(&mut report);
        self.validate_resources(&mut report);
        self.validate_dependencies(&mut report);
        self.validate_services(&mut report);
        report
    }

    fn validate_identity(&self, report: &mut ValidationReport) {
        let name = self.extension.name.trim();
        if name.is_empty() {
            report.error("extension.name", "must not be empty");
        } else if name.chars().count() > 128 {
            report.error("extension.name", "must be at most 128 characters");
        }
        let description = self.extension.description.trim();
        if description.is_empty() {
            report.error("extension.description", "must not be empty");
        } else if description.len() > 4096 {
            report.error("extension.description", "must be at most 4096 bytes");
        }
        for (field, value) in [
            ("extension.license", self.extension.license.as_deref()),
            ("extension.repository", self.extension.repository.as_deref()),
            ("extension.homepage", self.extension.homepage.as_deref()),
        ] {
            if value.is_some_and(|value| value.len() > 2048) {
                report.error(field, "must be at most 2048 bytes");
            }
        }
        if self.extension.authors.len() > 32 {
            report.error("extension.authors", "must contain at most 32 entries");
        }
    }

    fn validate_compatibility(&self, report: &mut ValidationReport) {
        let host = host_version();
        if !self.compatibility.bsh.matches(&host) {
            report.error(
                "compatibility.bsh",
                format!(
                    "requires bsh {}, this host is {host}",
                    self.compatibility.bsh
                ),
            );
        }
        let api = extension_api_version();
        if !self.compatibility.extension_api.matches(&api) {
            report.error(
                "compatibility.extension_api",
                format!(
                    "requires extension API {}, this host implements {api}",
                    self.compatibility.extension_api
                ),
            );
        }
        if let Some(ui) = &self.compatibility.ui_api
            && !ui.matches(&api)
        {
            report.warn(
                "compatibility.ui_api",
                format!("declares UI API {ui}; this host validates UI documents at {api}"),
            );
        }
    }

    fn validate_runtime(&self, report: &mut ValidationReport) {
        match self.runtime.kind {
            RuntimeKind::Builtin => {
                if let Some(entry) = &self.runtime.entry
                    && let Err(reason) = validate_builtin_entry(entry)
                {
                    report.error("runtime.entry", reason);
                }
            }
            RuntimeKind::Declarative => {
                if self.runtime.entry.is_some() {
                    report.error(
                        "runtime.entry",
                        "the declarative runtime reads contribution files and has no entry point",
                    );
                }
            }
            RuntimeKind::Process | RuntimeKind::Mcp => {
                match &self.runtime.entry {
                    None => report.error(
                        "runtime.entry",
                        if self.runtime.kind == RuntimeKind::Mcp {
                            "the MCP runtime needs a server command or a package-relative executable"
                        } else {
                            "the process runtime needs a package-relative executable or an allowlisted command"
                        },
                    ),
                    Some(entry) => {
                        if let Err(reason) = validate_process_entry(entry) {
                            report.error("runtime.entry", reason);
                        }
                    }
                }
                if let Some(protocol) = &self.runtime.protocol {
                    let expected = if self.runtime.kind == RuntimeKind::Mcp {
                        "mcp"
                    } else {
                        "jsonrpc-2.0"
                    };
                    if protocol != expected {
                        report.error(
                            "runtime.protocol",
                            format!("the supported protocol for this runtime is \"{expected}\""),
                        );
                    }
                }
            }
            // A VS Code package without code (theme, grammar, snippets, keymaps,
            // language pack, extension pack) has no entry to run.
            RuntimeKind::Vscode if self.runtime.entry.is_none() => {}
            RuntimeKind::Cordis | RuntimeKind::Vscode => match &self.runtime.entry {
                None => report.error(
                    "runtime.entry",
                    "the Cordis runtime needs a package-relative JavaScript entry",
                ),
                Some(entry) => match validate_relative_path(entry) {
                    Ok(path) => {
                        if !matches!(
                            path.extension().and_then(|value| value.to_str()),
                            Some("js" | "cjs" | "mjs")
                        ) {
                            report.error("runtime.entry", "must name a .js, .cjs or .mjs file");
                        }
                    }
                    Err(reason) => report.error("runtime.entry", reason),
                },
            },
            RuntimeKind::WasmComponent | RuntimeKind::Extism => match &self.runtime.entry {
                None => report.error(
                    "runtime.entry",
                    if self.runtime.kind == RuntimeKind::Extism {
                        "the Extism runtime needs a package-relative .wasm plugin"
                    } else {
                        "the wasm-component runtime needs a package-relative .wasm file"
                    },
                ),
                Some(entry) => match validate_relative_path(entry) {
                    Ok(path) => {
                        if path.extension().and_then(|value| value.to_str()) != Some("wasm") {
                            report.error("runtime.entry", "must name a .wasm file");
                        }
                    }
                    Err(reason) => report.error("runtime.entry", reason),
                },
            },
        }
        // Only a runtime that actually starts a process must request process.execute;
        // a declarative VS Code package runs nothing.
        if (self.runtime.kind == RuntimeKind::Cordis
            || (self.runtime.kind == RuntimeKind::Vscode && self.runtime.entry.is_some()))
            && !self
                .capabilities
                .required
                .contains(&Capability::ProcessExecute)
        {
            report.error(
                "capabilities.required",
                if self.runtime.kind == RuntimeKind::Vscode {
                    "the VS Code runtime spawns the extension host and must request process.execute"
                } else {
                    "the Cordis runtime spawns Node and must request process.execute"
                },
            );
        }
        if self.runtime.args.len() > 64 {
            report.error("runtime.args", "must contain at most 64 arguments");
        }
        for (index, argument) in self.runtime.args.iter().enumerate() {
            if argument.len() > 4096 || argument.contains('\0') {
                report.error(
                    format!("runtime.args[{index}]"),
                    "must be at most 4096 bytes and contain no NUL",
                );
            }
        }
        if self.runtime.env.len() > 64 {
            report.error("runtime.env", "must contain at most 64 variables");
        }
        for (key, value) in &self.runtime.env {
            if !valid_env_name(key) {
                report.error(
                    format!("runtime.env.{key}"),
                    "variable names use ASCII letters, digits and underscores and cannot start with a digit",
                );
            }
            if is_dangerous_env(key) {
                report.error(
                    format!("runtime.env.{key}"),
                    "this variable can change how the process loads code and is not settable by a package",
                );
            }
            if value.len() > 4096 || value.contains('\0') {
                report.error(
                    format!("runtime.env.{key}"),
                    "must be at most 4096 bytes and contain no NUL",
                );
            }
        }
    }

    fn validate_capabilities(&self, report: &mut ValidationReport) {
        let mut required = BTreeSet::new();
        for capability in &self.capabilities.required {
            if !required.insert(*capability) {
                report.error(
                    "capabilities.required",
                    format!("capability {capability} is listed twice"),
                );
            }
        }
        let mut optional = BTreeSet::new();
        for capability in &self.capabilities.optional {
            if !optional.insert(*capability) {
                report.error(
                    "capabilities.optional",
                    format!("capability {capability} is listed twice"),
                );
            }
            if required.contains(capability) {
                report.warn(
                    "capabilities",
                    format!("{capability} is both required and optional; required wins"),
                );
            }
        }
    }

    fn validate_contributions(&self, report: &mut ValidationReport) {
        let mut seen: BTreeMap<&ContributionId, ContributionKind> = BTreeMap::new();
        for (kind, id) in self.all_contributions() {
            if let Some(previous) = seen.insert(id, kind) {
                report.error(
                    "contributes",
                    format!(
                        "contribution id {id:?} is declared as both {} and {}",
                        previous.as_str(),
                        kind.as_str()
                    ),
                );
            }
        }
        for provider in &self.contributes.capability_providers {
            if seen.insert(&provider.id, ContributionKind::Tool).is_some() {
                report.error(
                    "contributes.capability_providers",
                    format!(
                        "contribution id {:?} is declared both as a capability provider and as another contribution",
                        provider.id
                    ),
                );
            }
            if let Err(reason) = provider.validate() {
                report.error(
                    format!("contributes.capability_providers.{}", provider.id.as_str()),
                    reason,
                );
            }
        }
        if self.contributes.capability_providers.len() > 256 {
            report.error(
                "contributes.capability_providers",
                "must contain at most 256 entries",
            );
        }
        if self.contributes.skills.len() > 256 {
            report.error("contributes.skills", "must contain at most 256 entries");
        }
        if self.contributes.hooks.len() > 32 {
            report.error("contributes.hooks", "must contain at most 32 points");
        }
        let mut seen_hooks = std::collections::BTreeSet::new();
        for point in &self.contributes.hooks {
            if !HOOK_POINTS.contains(&point.as_str()) {
                report.error(
                    format!("contributes.hooks.{point}"),
                    "is not a hook point this host dispatches",
                );
            }
            if !seen_hooks.insert(point) {
                report.error(
                    format!("contributes.hooks.{point}"),
                    "is declared more than once",
                );
            }
        }
        if !self.contributes.hooks.is_empty() {
            if !matches!(
                self.runtime.kind,
                RuntimeKind::Extism | RuntimeKind::WasmComponent
            ) {
                report.error(
                    "contributes.hooks",
                    "observe hooks are delivered by the extism and wasm-component runtimes in this build",
                );
            }
            if !self
                .capabilities
                .required
                .contains(&Capability::HooksObserve)
            {
                report.error(
                    "contributes.hooks",
                    "requires capabilities.required = [\"hooks.observe\"]",
                );
            }
        }
        if self.all_contributions().is_empty()
            && self.contributes.skills.is_empty()
            && self.contributes.events.is_empty()
            && self.contributes.publishes.is_empty()
            && self.contributes.hooks.is_empty()
            && self.contributes.capability_providers.is_empty()
        {
            report.warn(
                "contributes",
                "the package declares no tools, commands, panels, prompts, contexts, workflows, themes or events",
            );
        }
        for (field, topics) in [
            ("contributes.events", &self.contributes.events),
            ("contributes.publishes", &self.contributes.publishes),
        ] {
            if topics.len() > 256 {
                report.error(field, "must contain at most 256 topics");
            }
            for topic in topics {
                if let Err(reason) = validate_topic(topic, field.ends_with("events")) {
                    report.error(field, format!("{topic:?}: {reason}"));
                }
            }
        }
        for kind in [
            ContributionKind::Tool,
            ContributionKind::Command,
            ContributionKind::Panel,
            ContributionKind::Prompt,
            ContributionKind::Context,
            ContributionKind::Workflow,
            ContributionKind::Theme,
            ContributionKind::Language,
            ContributionKind::Integration,
            ContributionKind::ModelProvider,
            ContributionKind::AgentProvider,
            ContributionKind::Preset,
        ] {
            if self.contribution_ids(kind).len() > 256 {
                report.error(
                    format!("contributes.{}", kind.as_str()),
                    "must contain at most 256 entries",
                );
            }
        }
        // Per-kind ceilings do not bound the aggregate: a manifest could
        // declare 256 of every kind. Cap the total declaration count too.
        let total: usize = [
            ContributionKind::Tool,
            ContributionKind::Command,
            ContributionKind::Panel,
            ContributionKind::Prompt,
            ContributionKind::Context,
            ContributionKind::Workflow,
            ContributionKind::Theme,
            ContributionKind::Language,
            ContributionKind::Integration,
            ContributionKind::ModelProvider,
            ContributionKind::AgentProvider,
            ContributionKind::Preset,
        ]
        .into_iter()
        .map(|kind| self.contribution_ids(kind).len())
        .sum::<usize>()
            + self.contributes.capability_providers.len();
        if total > 1_024 {
            report.error(
                "contributes",
                "must declare at most 1024 contributions in total",
            );
        }
    }

    fn validate_configuration(&self, report: &mut ValidationReport) {
        let Some(configuration) = &self.configuration else {
            return;
        };
        if let Some(schema) = &configuration.schema {
            match validate_relative_path(schema) {
                Ok(path) => {
                    if path.extension().and_then(|value| value.to_str()) != Some("json") {
                        report.error("configuration.schema", "must name a .json schema");
                    }
                }
                Err(reason) => report.error("configuration.schema", reason),
            }
        }
        if let Some(defaults) = &configuration.defaults {
            match toml::to_string(defaults) {
                Ok(text) if text.len() > 64 * 1024 => {
                    report.error("configuration.defaults", "must be at most 64 KiB");
                }
                Err(error) => report.error(
                    "configuration.defaults",
                    format!("cannot be serialized: {error}"),
                ),
                Ok(_) => {}
            }
        }
    }

    fn validate_resources(&self, report: &mut ValidationReport) {
        let resources = &self.resources;
        if let Some(value) = resources.max_memory_mb
            && (value == 0 || value > HARD_MAX_MEMORY_MB)
        {
            report.error(
                "resources.max_memory_mb",
                format!("must be 1..={HARD_MAX_MEMORY_MB}"),
            );
        }
        if let Some(value) = resources.max_execution_ms
            && (value == 0 || value > HARD_MAX_EXECUTION_MS)
        {
            report.error(
                "resources.max_execution_ms",
                format!("must be 1..={HARD_MAX_EXECUTION_MS}"),
            );
        }
        if let Some(value) = resources.max_concurrent_calls
            && (value == 0 || value > HARD_MAX_CONCURRENT_CALLS)
        {
            report.error(
                "resources.max_concurrent_calls",
                format!("must be 1..={HARD_MAX_CONCURRENT_CALLS}"),
            );
        }
        if let Some(value) = resources.max_output_bytes
            && (value == 0 || value > HARD_MAX_OUTPUT_BYTES)
        {
            report.error(
                "resources.max_output_bytes",
                format!("must be 1..={HARD_MAX_OUTPUT_BYTES}"),
            );
        }
        if let Some(value) = resources.max_table_elements
            && (value == 0 || value > HARD_MAX_TABLE_ELEMENTS)
        {
            report.error(
                "resources.max_table_elements",
                format!("must be 1..={HARD_MAX_TABLE_ELEMENTS}"),
            );
        }
    }

    fn validate_dependencies(&self, report: &mut ValidationReport) {
        if self.dependencies.len() > 64 {
            report.error("dependencies", "must contain at most 64 entries");
        }
        for id in self.dependencies.keys() {
            if id == &self.extension.id {
                report.error("dependencies", "a package cannot depend on itself");
            }
        }
    }

    fn validate_services(&self, report: &mut ValidationReport) {
        if self.services.provides.len() > 64 {
            report.error("services.provides", "must contain at most 64 entries");
        }
        if self.services.requires.len() > 64 {
            report.error("services.requires", "must contain at most 64 entries");
        }

        let mut provided = BTreeSet::new();
        for (index, service) in self.services.provides.iter().enumerate() {
            let field = format!("services.provides[{index}]");
            if let Some(reason) = validate_service_identifier(&service.name).err() {
                report.error(format!("{field}.name"), reason);
            }
            if let Some(reason) = validate_service_identifier(&service.contract).err() {
                report.error(format!("{field}.contract"), reason);
            }
            let key = (
                service.scope,
                service.name.as_str(),
                service.contract.as_str(),
            );
            if !provided.insert(key) {
                report.error(&field, "duplicate service provider declaration");
            }
        }

        let mut required = BTreeSet::new();
        for (index, service) in self.services.requires.iter().enumerate() {
            let field = format!("services.requires[{index}]");
            if let Some(reason) = validate_service_identifier(&service.name).err() {
                report.error(format!("{field}.name"), reason);
            }
            if let Some(reason) = validate_service_identifier(&service.contract).err() {
                report.error(format!("{field}.contract"), reason);
            }
            let key = (
                service.scope,
                service.name.as_str(),
                service.contract.as_str(),
            );
            if !required.insert(key) {
                report.error(&field, "duplicate service requirement declaration");
            }
        }
    }

    /// The trust level this package is loaded at. Built-in manifests are
    /// linked in; everything read from disk is local until a publisher
    /// verification path exists.
    pub fn default_trust(&self) -> TrustLevel {
        if self.runtime.kind == RuntimeKind::Builtin {
            TrustLevel::Builtin
        } else {
            TrustLevel::Local
        }
    }
}

/// Validate a stable service or contract identifier.
fn validate_service_identifier(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 128 {
        return Err("must contain 1..=128 bytes".into());
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-_".contains(&byte))
        || value.starts_with('.')
        || value.ends_with('.')
        || value.contains("..")
    {
        return Err("must use lowercase ASCII letters, digits, '.', '-' or '_' and cannot contain empty dotted segments".into());
    }
    Ok(())
}

/// Validate a package-relative path: no absolute paths, no parent traversal,
/// no Windows drive or backslash forms.
pub fn validate_relative_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".to_string());
    }
    if trimmed.contains('\\') {
        return Err("path must use '/' separators".to_string());
    }
    if trimmed.contains('\0') {
        return Err("path must contain no NUL".to_string());
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err("path must be package-relative, not absolute".to_string());
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {
                return Err("path must not contain '.' components".to_string());
            }
            Component::ParentDir => {
                return Err("path must not contain '..' components".to_string());
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("path must be package-relative".to_string());
            }
        }
    }
    Ok(path.to_path_buf())
}

fn validate_builtin_entry(entry: &str) -> Result<(), String> {
    if entry.trim().is_empty() {
        return Err("a built-in entry must not be empty".to_string());
    }
    if entry.contains('/') || entry.contains('\\') || entry.contains("..") {
        return Err("a built-in entry is an id, not a path".to_string());
    }
    Ok(())
}

fn validate_process_entry(entry: &str) -> Result<(), String> {
    if entry.trim().is_empty() {
        return Err("a process entry must not be empty".to_string());
    }
    if is_allowlisted_command(entry) {
        return Ok(());
    }
    let path = validate_relative_path(entry)?;
    if path.components().count() == 1 && entry.ends_with(".exe") {
        return Err("a bare .exe name is not an allowlisted command".to_string());
    }
    Ok(())
}

/// Bare commands the host will start without a package-relative path. Every
/// one still needs an explicit process.execute grant; this list only decides
/// whether the host can find it at all.
pub fn is_allowlisted_command(entry: &str) -> bool {
    matches!(
        entry,
        "python3" | "python" | "node" | "bun" | "deno" | "sh" | "bash"
    )
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|character: char| character.is_ascii_digit())
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// Whether an environment variable may alter the loader or interpreter
/// environment of the host that launches a sandboxed child.
pub fn is_dangerous_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PATH" | "LD_PRELOAD" | "LD_LIBRARY_PATH" | "DYLD_INSERT_LIBRARIES" | "DYLD_LIBRARY_PATH"
    ) || upper.starts_with("DYLD_")
        || upper == "PYTHONPATH"
        || upper == "NODE_OPTIONS"
}

fn validate_topic(topic: &str, allow_wildcard: bool) -> Result<(), String> {
    if topic.is_empty() || topic.len() > 128 {
        return Err("a topic must be 1..=128 bytes".to_string());
    }
    let segments: Vec<&str> = topic.split('.').collect();
    if segments.iter().all(|segment| *segment == "*") {
        return Err("a topic needs at least one non-wildcard segment".to_string());
    }
    for (index, segment) in segments.iter().enumerate() {
        if *segment == "*" {
            if !allow_wildcard || index != segments.len() - 1 {
                return Err(
                    "'*' is only allowed as the final segment of a subscription topic".to_string(),
                );
            }
            continue;
        }
        if segment.is_empty() {
            return Err("topic segments must not be empty".to_string());
        }
        if !segment.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '-'
                || character == '_'
        }) {
            return Err(format!(
                "topic segment {segment:?} may only contain lowercase letters, digits, '-' and '_'"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> String {
        r#"
schema_version = "1.0"

[extension]
id = "com.example.git-assistant"
name = "Git Assistant"
version = "1.0.0"
description = "Git tools for the BSH agent"
authors = ["Example Developer"]
license = "MIT"
repository = "https://example.com/git-assistant"

[compatibility]
bsh = ">=3.0.0, <4.0.0"
extension_api = "^1.0"

[runtime]
kind = "declarative"
startup = "on-demand"

[capabilities]
required = ["agent.tools.register", "workspace.read"]
optional = ["workspace.write"]

[contributes]
tools = ["git.status", "git.diff"]
commands = ["git.refresh"]
panels = ["git.panel"]
events = ["workspace.opened"]
publishes = ["git.changed"]

[resources]
max_memory_mb = 128
max_execution_ms = 5000
max_concurrent_calls = 4
"#
        .to_string()
    }

    fn parse(text: &str) -> Manifest {
        Manifest::parse(text, Path::new("extension.toml")).expect("manifest parses")
    }

    #[test]
    fn a_complete_manifest_parses_and_validates() {
        let manifest = parse(&sample());
        assert_eq!(manifest.extension.id.as_str(), "com.example.git-assistant");
        assert_eq!(manifest.extension.version, Version::new(1, 0, 0));
        assert_eq!(manifest.contributes.tools.len(), 2);
        assert_eq!(manifest.resources.memory_mb(), 128);
        let report = manifest.validate();
        assert!(report.is_valid(), "{report:?}");
        assert!(report.warnings.is_empty(), "{report:?}");
    }

    #[test]
    fn service_contracts_parse_and_validate() {
        let text = sample().replace(
            "[resources]",
            r#"[services]
provides = [{ name = "com.example.search", contract = "com.example.search-api", version = "1.2.0", scope = "workspace" }]
requires = [{ name = "com.example.cache", contract = "com.example.cache-api", version = "^2.0", scope = "session", optional = true }]

[resources]"#,
        );
        let manifest = parse(&text);
        assert_eq!(manifest.services.provides.len(), 1);
        assert_eq!(manifest.services.requires.len(), 1);
        assert!(manifest.validate().is_valid(), "{:?}", manifest.validate());
    }

    #[test]
    fn invalid_and_duplicate_service_contracts_are_refused() {
        let text = sample().replace(
            "[resources]",
            r#"[services]
provides = [
  { name = "Bad Service", contract = "com.example.api", version = "1.0.0", scope = "host" },
  { name = "com.example.search", contract = "com.example.api", version = "1.0.0", scope = "host" },
  { name = "com.example.search", contract = "com.example.api", version = "2.0.0", scope = "host" }
]

[resources]"#,
        );
        let report = parse(&text).validate();
        assert!(!report.is_valid(), "{report:?}");
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "services.provides[0].name")
        );
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "services.provides[2]")
        );
    }

    #[test]
    fn unknown_fields_are_refused() {
        let text = sample().replace(
            "schema_version = \"1.0\"",
            "schema_version = \"1.0\"\nsurprise = true",
        );
        assert!(Manifest::parse(&text, Path::new("extension.toml")).is_err());
    }

    #[test]
    fn an_unsupported_schema_version_is_an_error() {
        let text = sample().replace("schema_version = \"1.0\"", "schema_version = \"2.0\"");
        let report = parse(&text).validate();
        assert!(!report.is_valid());
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "schema_version")
        );
    }

    #[test]
    fn an_incompatible_host_range_is_an_error() {
        let text = sample().replace(">=3.0.0, <4.0.0", ">=999.0.0");
        let report = parse(&text).validate();
        assert!(!report.is_valid());
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "compatibility.bsh")
        );
    }

    #[test]
    fn process_entry_rejects_traversal_and_absolute_paths() {
        for entry in ["../escape", "/bin/sh", "tools/../../escape", "a\\\\b"] {
            assert!(
                validate_relative_path(entry).is_err(),
                "{entry:?} should be refused"
            );
        }
        assert!(validate_relative_path("bin/server").is_ok());
        assert!(validate_process_entry("python3").is_ok());
        assert!(validate_process_entry("/usr/bin/python3").is_err());
    }

    #[test]
    fn a_declarative_package_cannot_declare_an_entry() {
        let text = sample().replace(
            "kind = \"declarative\"",
            "kind = \"declarative\"\nentry = \"bin/server\"",
        );
        let report = parse(&text).validate();
        assert!(!report.is_valid());
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "runtime.entry")
        );
    }

    #[test]
    fn resource_requests_are_capped() {
        let text = sample().replace("max_memory_mb = 128", "max_memory_mb = 100_000");
        let report = parse(&text).validate();
        assert!(!report.is_valid());
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "resources.max_memory_mb")
        );
    }

    #[test]
    fn dangerous_environment_variables_are_refused() {
        let text = sample().replace(
            "[resources]",
            "[runtime.env]\nLD_PRELOAD = \"/tmp/evil.so\"\n\n[resources]",
        );
        let report = parse(&text).validate();
        assert!(!report.is_valid());
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "runtime.env.LD_PRELOAD")
        );
    }

    #[test]
    fn one_contribution_id_cannot_have_two_kinds() {
        let text = sample().replace(
            "commands = [\"git.refresh\"]",
            "commands = [\"git.status\"]",
        );
        let report = parse(&text).validate();
        assert!(!report.is_valid());
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "contributes")
        );
    }

    #[test]
    fn hooks_require_extism_and_the_observe_capability() {
        let text = sample().replace(
            "[contributes]",
            "[contributes]\nhooks = [\"model.request\"]",
        );
        let report = parse(&text).validate();
        assert!(!report.is_valid(), "{report:?}");
        let hook_errors: Vec<_> = report
            .errors
            .iter()
            .filter(|issue| issue.field.starts_with("contributes.hooks"))
            .collect();
        assert_eq!(
            hook_errors.len(),
            2,
            "runtime and capability are both refused: {report:?}"
        );
    }

    /// A wasm component can observe hooks; the runtime delivers the batch
    /// through its own `on-event` export, so the same capability governs it.
    #[test]
    fn a_wasm_component_may_observe_hooks() {
        let text = sample()
            .replace(
                "kind = \"declarative\"\nstartup = \"on-demand\"",
                "kind = \"wasm-component\"\nentry = \"plugin.wasm\"\nstartup = \"on-demand\"",
            )
            .replace(
                "required = [\"agent.tools.register\", \"workspace.read\"]",
                "required = [\"agent.tools.register\", \"workspace.read\", \"hooks.observe\"]",
            )
            .replace("[contributes]", "[contributes]\nhooks = [\"turn.start\"]");
        let report = parse(&text).validate();
        assert!(report.is_valid(), "{report:?}");
    }

    #[test]
    fn an_unknown_hook_point_is_refused() {
        let text = sample().replace(
            "[contributes]",
            "[contributes]\nhooks = [\"model.telepathy\"]",
        );
        let report = parse(&text).validate();
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "contributes.hooks.model.telepathy")
        );
    }

    #[test]
    fn a_skill_and_a_tool_may_not_share_an_id() {
        let text = sample().replace(
            "commands = [\"git.refresh\"]",
            "commands = [\"git.refresh\"]\nskills = [\"git.status\"]",
        );
        let report = parse(&text).validate();
        assert!(!report.is_valid(), "{report:?}");
        assert!(
            report
                .errors
                .iter()
                .any(|issue| issue.field == "contributes")
        );
    }

    #[test]
    fn a_capability_in_both_lists_is_a_warning_not_an_error() {
        let text = sample().replace(
            "optional = [\"workspace.write\"]",
            "optional = [\"workspace.read\"]",
        );
        let report = parse(&text).validate();
        assert!(report.is_valid(), "{report:?}");
        assert!(
            report
                .warnings
                .iter()
                .any(|issue| issue.field == "capabilities")
        );
    }

    #[test]
    fn event_topics_are_validated() {
        for topic in ["workspace.opened", "tool.*", "agent.completed"] {
            assert!(
                validate_topic(topic, topic.ends_with('*')).is_ok(),
                "{topic}"
            );
        }
        for topic in ["Workspace.Opened", "workspace..opened", "*", "a.*.b"] {
            assert!(validate_topic(topic, true).is_err(), "{topic}");
        }
    }

    #[test]
    fn the_wasm_table_ceiling_is_manifest_backed_with_a_memory_derived_default() {
        let default = ResourcesSpec::default();
        assert_eq!(default.table_elements(), 256 * 128);
        let small = ResourcesSpec {
            max_memory_mb: Some(1),
            ..ResourcesSpec::default()
        };
        assert_eq!(
            small.table_elements(),
            1024,
            "the floor keeps tiny tables usable"
        );
        let explicit = ResourcesSpec {
            max_table_elements: Some(4096),
            ..ResourcesSpec::default()
        };
        assert_eq!(explicit.table_elements(), 4096);
    }

    #[test]
    fn manifests_round_trip_through_toml() {
        let manifest = parse(&sample());
        let text = toml::to_string_pretty(&manifest).expect("serialize");
        let read = parse(&text);
        assert_eq!(read.extension.id, manifest.extension.id);
        assert_eq!(read.contributes.tools, manifest.contributes.tools);
    }
}
