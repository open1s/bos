//! The resolution layer: one session's concrete values.

use std::path::PathBuf;

use serde_json::Value;

use super::global::{GlobalSettings, ModelRef, PolicyMode, Preset, SandboxChoice, WorkspaceRef};
use super::workspace::WorkspaceSettings;
use super::{TranscriptPolicy, dir};

/// One skill source after resolution: the label, the expanded path, and whether
/// the directory is actually there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSource {
    /// The display name the pane shows and the card's initial comes from.
    pub(crate) name: String,
    /// The path as stored, with the tilde still in it, for display.
    pub(crate) path: String,
    /// The expanded directory a scan would read.
    pub(crate) dir: PathBuf,
    /// Whether the reader left it switched on.
    pub(crate) enabled: bool,
    /// Whether the directory is there.
    pub(crate) exists: bool,
    /// How many skills this source contributed AFTER dedupe. A source that lost
    /// every name to an earlier one counts what it still owns, which is what the
    /// card's number means to a reader: "what do I get from here".
    pub(crate) count: usize,
}

/// One skill, already deduplicated, with the source it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredSkill {
    /// The skill's own name, from its frontmatter.
    pub(crate) name: String,
    /// The one-line description from its frontmatter.
    pub(crate) description: String,
    /// The skill's own directory.
    pub(crate) dir: PathBuf,
    /// The skill's manifest, `<dir>/SKILL.md`. This is what the build registers:
    /// the agent crate parses frontmatter from the file, so handing it the file
    /// keeps one reader authoritative.
    pub(crate) manifest: PathBuf,
    /// The name of the source that supplied it.
    pub(crate) source: String,
    /// Whether the reader switched THIS skill off. A skill that lost the name to
    /// an earlier source is not listed at all, so this is only ever the shadowing
    /// copy's flag.
    pub(crate) enabled: bool,
    /// Whether the manifest restricts the skill to user invocation
    /// (`disable-model-invocation: true`). The agent crate's own frontmatter
    /// reader sets it, so the palette and the build cannot disagree.
    pub(crate) user_only: bool,
}

/// The connection and model facts one request needs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Connection {
    /// The API base URL, owned by the provider rather than by the model.
    pub(crate) base_url: String,
    /// The vault entry the provider named, if any.
    pub(crate) api_key_vault: Option<String>,
    /// The full API model id, not the nickname the reader sees.
    pub(crate) model: String,
    /// The wire protocol, or none to follow the model.
    pub(crate) api_mode: Option<String>,
    /// Declared input types; none is undeclared, which reads as permissive.
    pub(crate) input_types: Option<Vec<String>>,
    /// The model's own output cap, when its leaf declares one.
    pub(crate) max_tokens: Option<u32>,
    /// The model's declared input context window, when its leaf names one.
    pub(crate) context_window: Option<u32>,
    /// The model's declared auto-compaction threshold, when its leaf names one.
    pub(crate) auto_compact_threshold: Option<u32>,
}

/// Why a turn cannot be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Neither the session nor the machine default names a model.
    NoModel,
    /// A name the provider tree no longer defines.
    UnknownModel(ModelRef),
    /// A preset id nothing defines. The reference rejects a missing definition
    /// rather than falling back, because the preset decides what the model sees.
    UnknownPreset(String),
    /// The preset sets `sandbox = "none"` under a ceiling narrower than full
    /// access. Turning confinement off can only widen, so the preset is
    /// refused (rule `preset-sandbox-widens`) and the shell stays confined.
    PresetSandboxWidens,
}

/// What the session carries into resolution.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SessionChoice {
    /// The model the session recorded, if any.
    pub(crate) model: Option<ModelRef>,
    /// The preset id the session recorded, if any.
    pub(crate) preset: Option<String>,
    /// The workspace this session belongs to, by id.
    pub(crate) workspace: Option<String>,
}

/// The session's permission, capped by the selected preset's ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionResolution {
    /// The mode the workspace agent section asks for, as stored.
    pub(crate) requested: String,
    /// The ceiling the selected preset declares, when it declares one.
    pub(crate) preset_ceiling: Option<String>,
    /// The mode in force: the lower of the request and the ceiling.
    pub(crate) effective: String,
    /// The ceiling that lowered the request, when one did.
    pub(crate) reduced_by: Option<String>,
}

impl PermissionResolution {
    /// Resolve one requested mode against one preset ceiling.
    pub(crate) fn resolve(requested: &str, preset_ceiling: Option<&str>) -> Self {
        let request = normalize_permission(requested);
        let ceiling = preset_ceiling
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(normalize_permission);
        let reduced_by = ceiling.filter(|value| permission_rank(value) < permission_rank(&request));
        let effective = reduced_by.clone().unwrap_or_else(|| request.clone());
        Self {
            requested: requested.to_string(),
            preset_ceiling: preset_ceiling
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            effective,
            reduced_by,
        }
    }
}

/// The rule a refused `sandbox = "none"` names.
pub(crate) const PRESET_SANDBOX_WIDENS: &str = "preset-sandbox-widens";

/// What a preset declared about the shell sandbox, and what is in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SandboxResolution {
    /// The preset's declaration, or none for "inherit".
    pub(crate) declared: Option<SandboxChoice>,
    /// Whether shell commands run under heel after resolution.
    pub(crate) heel: bool,
    /// Whether the SETTINGS master switch is off, independent of whether it
    /// changed this turn's confinement.
    pub(crate) switch_off: bool,
    /// The shell is unconfined because the preset asked for it (not because
    /// the permission released it). This is the state the UI must label.
    pub(crate) off_by_preset: bool,
    /// The shell is unconfined because the READER switched the sandbox off in
    /// the settings. True only when that switch actually changed this turn's
    /// confinement: a permission already at full access had released it, so the
    /// release keeps its own attribution instead.
    pub(crate) off_by_settings: bool,
    /// The rule of a refused declaration; the shell then stays confined.
    pub(crate) refusal: Option<&'static str>,
}

impl SandboxResolution {
    /// Resolve the master switch, one preset declaration, its ceiling and the
    /// permission in force.
    pub(crate) fn resolve(
        sandbox_enabled: bool,
        declared: Option<SandboxChoice>,
        preset_ceiling: Option<&str>,
        effective_permission: &str,
    ) -> Self {
        let heel = !is_full_access(effective_permission);
        let mut resolved = match declared {
            // Inherit: today's behaviour, unchanged. An absent field can never
            // widen, because the permission alone decides confinement.
            None => Self {
                declared,
                heel,
                switch_off: !sandbox_enabled,
                off_by_preset: false,
                off_by_settings: false,
                refusal: None,
            },
            // The narrowing arm: heel is a ceiling on the shell, so it applies
            // even when the session is full access.
            Some(SandboxChoice::Heel) => Self {
                declared,
                heel: true,
                switch_off: !sandbox_enabled,
                off_by_preset: false,
                off_by_settings: false,
                refusal: None,
            },
            Some(SandboxChoice::Off) => {
                let permitted = preset_ceiling.is_some_and(is_full_access)
                    && is_full_access(effective_permission);
                Self {
                    declared,
                    heel: !permitted,
                    switch_off: !sandbox_enabled,
                    off_by_preset: permitted,
                    off_by_settings: false,
                    refusal: (!permitted).then_some(PRESET_SANDBOX_WIDENS),
                }
            }
        };
        if !sandbox_enabled && resolved.heel {
            resolved.heel = false;
            resolved.off_by_settings = true;
        }
        resolved
    }

    /// The shell runs unconfined because a POLICY said so - a preset's own arm
    /// or the settings master switch - rather than because the permission
    /// released it.
    pub(crate) fn off_by_policy(&self) -> bool {
        self.off_by_preset || self.off_by_settings
    }

    /// The master switch is currently overriding a preset that asked for heel.
    pub(crate) fn overrides_preset(&self) -> bool {
        self.off_by_settings && self.declared == Some(SandboxChoice::Heel)
    }
}

/// The reason an unconfined result carries, in precedence order.
pub(crate) fn sandbox_off_reason(sandbox: &SandboxResolution) -> Option<&'static str> {
    if sandbox.off_by_settings {
        Some(agent::tools::bash::SANDBOX_SETTINGS_OFF_REASON)
    } else if sandbox.off_by_preset {
        Some(agent::tools::bash::PRESET_SANDBOX_OFF_REASON)
    } else {
        None
    }
}

/// Whether one stored permission string names the full-access tier.
pub(crate) fn is_full_access(value: &str) -> bool {
    permission_rank(value) == permission_rank("danger-full-access")
}

/// Rank one permission string for the preset ceiling.
pub(crate) fn permission_rank(value: &str) -> u8 {
    match value.trim() {
        "danger-full-access" => 2,
        "workspace-write" => 1,
        _ => 0,
    }
}

/// Map a stored permission string onto one of the three known tiers.
fn normalize_permission(value: &str) -> String {
    match value.trim() {
        "danger-full-access" => "danger-full-access".to_string(),
        "workspace-write" => "workspace-write".to_string(),
        _ => "read-only".to_string(),
    }
}

/// The model a build will use, or why it cannot.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ModelChoice {
    /// A name resolved against the provider tree.
    Found {
        /// The name that resolved.
        reference: ModelRef,
        /// The connection it resolved to.
        connection: Connection,
    },
    /// This session names no model.
    Unchosen,
    /// A name that no longer resolves. Never replaced by another.
    Missing {
        /// The name that did not resolve.
        reference: ModelRef,
    },
}

impl ModelChoice {
    /// The connection a turn would use, or none while it cannot be sent.
    pub(crate) fn connection(&self) -> Option<&Connection> {
        match self {
            Self::Found { connection, .. } => Some(connection),
            _ => None,
        }
    }

    /// The name in effect, whether or not it resolves.
    pub(crate) fn reference(&self) -> Option<&ModelRef> {
        match self {
            Self::Found { reference, .. } | Self::Missing { reference, .. } => Some(reference),
            Self::Unchosen => None,
        }
    }

    /// Why a turn is refused, or none while it can be sent.
    pub(crate) fn refusal(&self) -> Option<Refusal> {
        match self {
            Self::Found { .. } => None,
            Self::Unchosen => Some(Refusal::NoModel),
            Self::Missing { reference, .. } => Some(Refusal::UnknownModel(reference.clone())),
        }
    }
}

/// Every value a build uses, once the three levels are folded together.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Resolution {
    /// Which model, or why there is none.
    pub(crate) model: ModelChoice,
    /// The workspace display name.
    pub(crate) name: String,
    /// The workspace root the tools are confined to.
    pub(crate) root: String,
    /// The preset id in effect, after the user default has been applied.
    pub(crate) preset_id: Option<String>,
    /// The preset it resolved to, once found.
    pub(crate) preset: Option<Preset>,
    /// Whether the master switch is off, so NO preset applies.
    pub(crate) presets_disabled: bool,
    /// Permission ceiling, or none to inherit the session's permission.
    pub(crate) preset_permission: Option<String>,
    /// Read roots; none inherits the workspace, empty allows nothing.
    pub(crate) preset_read: Option<Vec<String>>,
    /// Write roots; none inherits the workspace, empty allows nothing.
    pub(crate) preset_write: Option<Vec<String>>,
    /// Denied path roots, always unioned.
    pub(crate) preset_deny: Vec<String>,
    /// Egress allowlist; none inherits, empty denies, entries intersect.
    pub(crate) preset_egress: Option<Vec<String>>,
    /// Hosted web-search override.
    pub(crate) preset_web_search: Option<bool>,
    /// Parallel tool-call override.
    pub(crate) preset_parallel_tool_calls: Option<bool>,
    /// Distributed-delegation override; none allows it.
    pub(crate) preset_distributed_delegate: Option<bool>,
    /// MCP tool allowlist, or none for every tool of the allowed servers.
    pub(crate) preset_mcp_tools: Option<Vec<String>>,
    /// Binary-shipped Rego module ids.
    pub(crate) preset_builtin_policy: Vec<String>,
    /// required or advisory policy mode; none means required.
    pub(crate) preset_policy_mode: Option<PolicyMode>,
    /// Explicit tool allowlist, or none for all bundle tools.
    pub(crate) preset_tools: Option<Vec<String>>,
    /// Explicit skill allowlist, or none for every enabled skill.
    pub(crate) preset_skills: Option<Vec<String>>,
    /// Explicit MCP server allowlist, or none for every connected server.
    pub(crate) preset_mcps: Option<Vec<String>>,
    /// Explicit installed-extension allowlist, or none for every enabled one.
    pub(crate) preset_extensions: Option<Vec<String>>,
    /// The preset's LLM persona, or none for the workspace prompt.
    pub(crate) preset_system_prompt: Option<String>,
    /// Whether the persona in force IS the whole system prompt.
    pub(crate) persona_complete: bool,
    /// The Rego module the resolved preset contributes.
    pub(crate) preset_policy: Option<String>,
    /// Whether the resolved preset's policy is trusted to apply.
    pub(crate) preset_trusted: bool,
    /// A preset id nothing defines.
    pub(crate) preset_missing: Option<String>,
    /// The plugins the preset mounts. The complete set, not a delta.
    pub(crate) plugins: Vec<String>,
    /// The system prompt.
    pub(crate) system_prompt: String,
    /// Reasoning effort, after the workspace's own override.
    pub(crate) reasoning_effort: Option<String>,
    /// Sampling temperature; none takes the coding default.
    pub(crate) temperature: Option<f32>,
    /// Completion cap; none takes the model's declared cap, then the coding
    /// default.
    pub(crate) max_tokens: Option<u32>,
    /// Run one turn's tool calls concurrently.
    pub(crate) parallel_tool_calls: bool,
    /// The session's permission and the preset ceiling folded into the mode in
    /// force. The one resolution every consumer reads.
    pub(crate) permission: PermissionResolution,
    /// The sandbox in force after the widening guard, with the rule a refusal
    /// named. A refused `none` resolves to heel, never to an unconfined shell.
    pub(crate) sandbox: SandboxResolution,
    /// Register the shell tool.
    pub(crate) bash_enabled: bool,
    /// Register the filesystem tools.
    pub(crate) file_tools_enabled: bool,
    /// Offer the model a hosted web-search tool.
    pub(crate) web_tools_enabled: bool,
    /// Attach the file-backed memory store.
    pub(crate) memory_enabled: bool,
    /// The memory file in effect.
    pub(crate) memory_path: PathBuf,
    /// Every skill source in effect, in precedence order (first wins).
    pub(crate) skill_sources: Vec<ResolvedSource>,

    /// Every discovered skill, deduplicated first-wins, with its source.
    pub(crate) skills: std::sync::Arc<Vec<DiscoveredSkill>>,
    /// Send-side token ceiling; 0 disables compaction.
    pub(crate) context_budget: usize,
    /// The token count that starts auto-compaction, when the model declares
    /// one; absent derives it from `context_budget`.
    pub(crate) auto_compact_threshold: Option<u32>,
    /// The project's own verification command, when it has one.
    pub(crate) verify_command: Option<String>,
    /// Seconds one LLM request may wait before the loop gives up on it.
    pub(crate) llm_timeout_secs: u64,
    /// Retries after the first attempt when a provider failure is transient.
    pub(crate) llm_max_retries: u32,
    /// Seconds one shell command may run before it is killed.
    pub(crate) shell_timeout_secs: u64,
    /// MCP servers, the global list merged with the workspace's.
    pub(crate) mcp_servers: Vec<Value>,
    /// Tool names switched off.
    pub(crate) disabled_tools: Vec<String>,
    /// Skill names switched off.
    pub(crate) disabled_skills: Vec<String>,
    /// Installed extensions switched off here.
    pub(crate) disabled_extensions: Vec<String>,
    /// How much of a turn the conversation renders.
    pub(crate) transcript_view: TranscriptPolicy,
    /// The interface language.
    pub(crate) lang: String,
    /// The palette mode.
    pub(crate) theme_mode: String,
    /// The conversation content size in px.
    pub(crate) content_font_size: u32,
    /// The content width a reader dragged out, or none for the reference clamp.
    pub(crate) content_width: Option<f32>,
    /// The sidebar width a reader dragged out, or none for the reference default.
    pub(crate) sidebar_width: Option<f32>,
    /// Show the coding view.
    pub(crate) developer_tools: bool,
    /// How much performance and usage detail to show.
    pub(crate) performance_usage: String,
    /// The session-list ordering a reader chose.
    pub(crate) session_sort: String,
}

/// Fold the three levels into the values a build uses, scanning the catalogue.
#[cfg(test)]
pub(crate) fn resolve(
    global: &GlobalSettings,
    workspace: &WorkspaceSettings,
    entry: Option<&WorkspaceRef>,
    session: &SessionChoice,
) -> Resolution {
    let (skill_sources, skills) = discover_skills(global, workspace, &workspace.disabled.skills);
    resolve_with_catalogue(
        global,
        workspace,
        entry,
        session,
        skill_sources,
        std::sync::Arc::new(skills),
    )
}

/// Fold the three levels with an already-scanned catalogue.
pub(crate) fn resolve_with_catalogue(
    global: &GlobalSettings,
    workspace: &WorkspaceSettings,
    entry: Option<&WorkspaceRef>,
    session: &SessionChoice,
    skill_sources: Vec<ResolvedSource>,
    skills: std::sync::Arc<Vec<DiscoveredSkill>>,
) -> Resolution {
    let chosen = session.model.as_ref().or(global.default_model.as_ref());
    let model = choose_model(global, chosen);

    let presets_disabled = !global.general.presets_active();
    let named = session
        .preset
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| global.default_preset.trim().to_string());
    let (preset, preset_missing) = if presets_disabled || named.is_empty() {
        (None, None)
    } else {
        let found = global.preset(&named);
        let missing = if found.is_none() {
            Some(named.clone())
        } else {
            None
        };
        (found, missing)
    };
    let plugins = preset
        .as_ref()
        .map(|p| p.plugins.clone())
        .unwrap_or_default();
    let preset_id = if presets_disabled || named.is_empty() {
        None
    } else {
        Some(named)
    };

    // The model node describes the model; the workspace says what it wants here.
    let (declared_effort, declared_cap, declared_window, declared_threshold) = match &model {
        ModelChoice::Found {
            reference,
            connection,
        } => (
            global
                .lookup(reference)
                .and_then(|(_, leaf)| leaf.reasoning_effort.clone()),
            connection.max_tokens.filter(|cap| *cap > 0),
            connection.context_window.filter(|window| *window > 0),
            connection
                .auto_compact_threshold
                .filter(|threshold| *threshold > 0),
        ),
        _ => (None, None, None, None),
    };
    // A workspace budget of zero disables compaction outright. Otherwise the
    // model's declared window and then the id's known family size fill it in,
    // falling back to the workspace budget for an unrecognised model.
    let context_budget = if workspace.agent.context_budget == 0 {
        0
    } else {
        declared_window
            .or_else(|| {
                model
                    .connection()
                    .and_then(|connection| super::context_window::detect(&connection.model))
            })
            .map(|window| window as usize)
            .unwrap_or(workspace.agent.context_budget)
    };

    // One permission resolution for this fold. The chip, the policy data and
    // the audit all read this value; nothing else computes the minimum.
    let permission = PermissionResolution::resolve(
        &workspace.agent.permission,
        preset
            .as_ref()
            .and_then(|preset| preset.permission.as_deref()),
    );
    let preset_sandbox = preset.as_ref().and_then(|preset| preset.sandbox);
    let preset_persona = preset
        .as_ref()
        .and_then(|preset| preset.system_prompt.as_ref())
        .filter(|text| !text.trim().is_empty());
    let persona_complete = match preset_persona {
        Some(_) => preset.as_ref().is_some_and(|preset| preset.complete),
        None => workspace.agent.complete,
    };
    let sandbox = SandboxResolution::resolve(
        global.general.sandbox_active(),
        preset_sandbox,
        preset
            .as_ref()
            .and_then(|preset| preset.permission.as_deref()),
        &permission.effective,
    );

    Resolution {
        model,
        name: entry.map(|e| e.name.clone()).unwrap_or_default(),
        root: entry.map(|e| e.root.clone()).unwrap_or_default(),
        preset_id,
        presets_disabled,
        preset_permission: preset.as_ref().and_then(|preset| preset.permission.clone()),
        preset_read: preset.as_ref().and_then(|preset| preset.read.clone()),
        preset_write: preset.as_ref().and_then(|preset| preset.write.clone()),
        preset_deny: preset
            .as_ref()
            .map(|preset| preset.deny.clone())
            .unwrap_or_default(),
        preset_egress: preset.as_ref().and_then(|preset| preset.egress.clone()),
        preset_web_search: preset.as_ref().and_then(|preset| preset.web_search),
        preset_parallel_tool_calls: preset
            .as_ref()
            .and_then(|preset| preset.parallel_tool_calls),
        preset_distributed_delegate: preset
            .as_ref()
            .and_then(|preset| preset.distributed_delegate),
        preset_mcp_tools: preset.as_ref().and_then(|preset| preset.mcp_tools.clone()),
        preset_builtin_policy: preset
            .as_ref()
            .map(|preset| preset.builtin_policy.clone())
            .unwrap_or_default(),
        preset_policy_mode: preset.as_ref().and_then(|preset| preset.policy_mode),
        preset_tools: preset.as_ref().and_then(|preset| preset.tools.clone()),
        preset_skills: preset.as_ref().and_then(|preset| preset.skills.clone()),
        preset_mcps: preset.as_ref().and_then(|preset| preset.mcps.clone()),
        preset_extensions: preset.as_ref().and_then(|preset| preset.extensions.clone()),
        preset_system_prompt: preset_persona.cloned(),
        preset_policy: preset.as_ref().and_then(|preset| preset.policy.clone()),
        preset_trusted: preset
            .as_ref()
            .map(|preset| preset.trusted)
            .unwrap_or(false),
        preset,
        preset_missing,
        plugins,
        system_prompt: workspace.agent.system_prompt.clone(),
        persona_complete,
        reasoning_effort: workspace.agent.reasoning_effort.clone().or(declared_effort),
        // A non-finite temperature cannot be serialized onto the wire at all,
        // so "NaN" reads as "no opinion" rather than failing every request.
        temperature: workspace
            .agent
            .temperature
            .filter(|value| value.is_finite()),
        max_tokens: workspace
            .agent
            .max_tokens
            .filter(|cap| *cap > 0)
            .or(declared_cap),
        parallel_tool_calls: workspace.agent.parallel_tool_calls,
        permission,
        sandbox,
        bash_enabled: workspace.agent.bash_enabled,
        file_tools_enabled: workspace.agent.file_tools_enabled,
        web_tools_enabled: workspace.agent.web_tools_enabled,
        memory_enabled: workspace.agent.memory_enabled,
        memory_path: match workspace.agent.memory_path.as_deref().map(str::trim) {
            Some(path) if !path.is_empty() => expand(path),
            _ => dir().join("memory.jsonl"),
        },
        skill_sources,
        skills,
        context_budget,
        auto_compact_threshold: declared_threshold,
        verify_command: workspace.agent.verify_command.clone(),
        llm_timeout_secs: workspace.agent.llm_timeout_secs,
        llm_max_retries: workspace.agent.llm_max_retries,
        shell_timeout_secs: workspace.agent.shell_timeout_secs,
        mcp_servers: merge_mcp(&global.mcp_servers, &workspace.agent.mcp_servers),
        disabled_tools: workspace.disabled.tools.clone(),
        disabled_skills: workspace.disabled.skills.clone(),
        disabled_extensions: workspace.disabled.extensions.clone(),
        transcript_view: TranscriptPolicy::resolve(&global.general.transcript_view),
        lang: global.general.lang.clone(),
        theme_mode: global.general.theme_mode.clone(),
        content_font_size: global.general.content_font_size,
        content_width: global.general.content_width,
        sidebar_width: global.general.sidebar_width,
        developer_tools: global.general.developer_tools,
        performance_usage: global.general.performance_usage.clone(),
        session_sort: global.general.session_sort.clone(),
    }
}

impl Resolution {
    /// Why a turn is refused, or none while it can be sent.
    pub(crate) fn refusal(&self) -> Option<Refusal> {
        if let Some(id) = &self.preset_missing {
            return Some(Refusal::UnknownPreset(id.clone()));
        }
        if self.sandbox.refusal.is_some() {
            return Some(Refusal::PresetSandboxWidens);
        }
        self.model.refusal()
    }
}

/// Every source in effect and the deduplicated skills they hold.
pub(crate) fn discover_skills(
    global: &GlobalSettings,
    workspace: &WorkspaceSettings,
    disabled: &[String],
) -> (Vec<ResolvedSource>, Vec<DiscoveredSkill>) {
    let mut sources: Vec<ResolvedSource> = Vec::new();
    // The workspace's own directory, when it names one, leads: it is the most
    // specific answer about this project.
    if let Some(own) = workspace
        .agent
        .skills_dir
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
    {
        sources.push(resolved_source(
            super::global::source_name_for(own),
            own.to_string(),
            true,
        ));
    }
    for source in global.skill_sources() {
        // A repeat of the workspace's own directory is one source, not two: the
        // pane would otherwise show the same path twice and count it twice.
        if sources.iter().any(|existing| existing.path == source.path) {
            continue;
        }
        sources.push(resolved_source(source.name, source.path, source.enabled));
    }

    let mut skills: Vec<DiscoveredSkill> = Vec::new();
    let mut claimed: std::collections::HashSet<String> = std::collections::HashSet::new();
    for source in sources.iter_mut() {
        if !source.enabled || !source.exists {
            continue;
        }
        for meta in scan_dir(&source.dir) {
            if !claimed.insert(meta.name.clone()) {
                continue;
            }
            source.count += 1;
            let enabled = !disabled.iter().any(|off| off == &meta.name);
            skills.push(DiscoveredSkill {
                name: meta.name,
                description: meta.description,
                dir: meta.dir,
                manifest: meta.manifest,
                source: source.name.clone(),
                enabled,
                user_only: meta.user_only,
            });
        }
    }
    (sources, skills)
}

/// One scanned catalogue and the fingerprint of the settings that produced it.
#[derive(Debug, Clone)]
struct CatalogueEntry {
    fingerprint: u64,
    sources: Vec<ResolvedSource>,
    skills: std::sync::Arc<Vec<DiscoveredSkill>>,
}

/// A fingerprint of every input a catalogue scan reads.
fn catalogue_fingerprint(global: &GlobalSettings, workspace: &WorkspaceSettings) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    global.skills_dir.hash(&mut hasher);
    for source in &global.skill_sources {
        source.name.hash(&mut hasher);
        source.path.hash(&mut hasher);
        source.enabled.hash(&mut hasher);
    }
    0xffu8.hash(&mut hasher);
    workspace.agent.skills_dir.hash(&mut hasher);
    0xfeu8.hash(&mut hasher);
    workspace.disabled.skills.hash(&mut hasher);
    hasher.finish()
}

/// The skill catalogue, cached until the settings that name it move.
#[derive(Debug, Default)]
pub(crate) struct SkillCatalogueCache {
    entry: std::sync::Mutex<Option<CatalogueEntry>>,
    generation: std::sync::atomic::AtomicU64,
    /// How many times this cache actually walked the sources.
    scans: std::sync::atomic::AtomicUsize,
}

impl SkillCatalogueCache {
    /// The catalogue for these settings, scanning only when an input moved.
    pub(crate) fn resolve(
        &self,
        global: &GlobalSettings,
        workspace: &WorkspaceSettings,
    ) -> (Vec<ResolvedSource>, std::sync::Arc<Vec<DiscoveredSkill>>) {
        let fingerprint = catalogue_fingerprint(global, workspace);
        if let Some(entry) = self.lock().as_ref()
            && entry.fingerprint == fingerprint
        {
            return (entry.sources.clone(), entry.skills.clone());
        }
        let (sources, skills) = discover_skills(global, workspace, &workspace.disabled.skills);
        self.scans
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let skills = std::sync::Arc::new(skills);
        *self.lock() = Some(CatalogueEntry {
            fingerprint,
            sources: sources.clone(),
            skills: skills.clone(),
        });
        // A NEW catalogue is a new generation, which is what the palette keys
        // its own cached rows on.
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (sources, skills)
    }

    /// How many times the sources have actually been walked.
    pub(crate) fn scans(&self) -> usize {
        self.scans.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many catalogues this cache has produced (or been told to forget).
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Forget the cached scan.
    pub(crate) fn invalidate(&self) {
        *self.lock() = None;
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The entry, recovering from a poisoned lock.
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<CatalogueEntry>> {
        self.entry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Clone for SkillCatalogueCache {
    fn clone(&self) -> Self {
        Self {
            entry: std::sync::Mutex::new(self.lock().clone()),
            generation: std::sync::atomic::AtomicU64::new(self.generation()),
            scans: std::sync::atomic::AtomicUsize::new(self.scans()),
        }
    }
}

impl PartialEq for SkillCatalogueCache {
    /// The cache is DERIVED state: two settings trees with the same fields are
    /// the same settings whether or not one of them has scanned yet.
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// One stored source, with its directory expanded and tested for existence.
fn resolved_source(name: String, path: String, enabled: bool) -> ResolvedSource {
    let dir = expand(&path);
    let exists = dir.is_dir();
    let name = if name.trim().is_empty() {
        super::global::source_name_for(&path)
    } else {
        name
    };
    ResolvedSource {
        name,
        path,
        dir,
        enabled,
        exists,
        count: 0,
    }
}

/// The skills one directory holds, through the agent crate's own reader.
fn scan_dir(dir: &std::path::Path) -> Vec<ScannedSkill> {
    let mut loader = agent::skills::SkillLoader::new(dir.to_path_buf());
    let Ok(metas) = loader.discover() else {
        return Vec::new();
    };
    metas
        .into_iter()
        .map(|meta| ScannedSkill {
            name: meta.name,
            description: meta.description,
            dir: meta
                .path
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| dir.to_path_buf()),
            manifest: meta.path,
            user_only: meta.user_only,
        })
        .collect()
}

/// A skill as its directory reported it, before dedupe assigns a source.
struct ScannedSkill {
    name: String,
    description: String,
    dir: PathBuf,
    manifest: PathBuf,
    user_only: bool,
}

/// Pick the model: the session's own choice, else none.
fn choose_model(global: &GlobalSettings, session_model: Option<&ModelRef>) -> ModelChoice {
    let Some(reference) = session_model.cloned() else {
        return ModelChoice::Unchosen;
    };
    match global.lookup(&reference) {
        Some((provider, leaf)) => ModelChoice::Found {
            reference: reference.clone(),
            connection: Connection {
                base_url: provider.base_url.clone(),
                api_key_vault: provider.api_key_vault.clone(),
                model: leaf.model.clone(),
                api_mode: leaf
                    .api_mode
                    .clone()
                    .or_else(|| global.family_protocol_of(&reference.provider).into()),
                input_types: leaf.input_types.clone(),
                max_tokens: leaf.max_tokens,
                context_window: leaf.context_window,
                auto_compact_threshold: leaf.auto_compact_threshold,
            },
        },
        None => ModelChoice::Missing { reference },
    }
}

/// Merge the two MCP lists, workspace last so it wins.
fn merge_mcp(global: &[Value], workspace: &[Value]) -> Vec<Value> {
    let mut merged = global.to_vec();
    for server in workspace {
        match mcp_name(server) {
            Some(name) => match merged
                .iter_mut()
                .find(|existing| mcp_name(existing) == Some(name))
            {
                Some(slot) => *slot = server.clone(),
                None => merged.push(server.clone()),
            },
            None => merged.push(server.clone()),
        }
    }
    merged
}

/// The name an MCP server entry is identified by.
fn mcp_name(server: &Value) -> Option<&str> {
    server
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
}

/// Resolve a config path, expanding a leading tilde.
fn expand(raw: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(raw).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::global::SkillSource;

    const GLOBAL: &str = r#"
schema_version = 1
skills_dir = "~/.bos/skills"
mcp_servers = [
  { name = "shared", url = "global" },
  { name = "only-global", url = "g" },
]

[general]
lang = "zh"

[providers.nvidia]
base_url = "http://127.0.0.1:11436/v1"
api_key = "sk-local"

[providers.nvidia."glm"]
model = "nvidia/z-ai/glm-5.3-flash"
reasoning_effort = "high"

[providers.nvidia."kimi"]
model = "nvidia/moonshotai/kimi-k3"

[presets.tight]
plugins = ["shell"]

[[workspaces]]
id = "w1"
name = "bsh"
root = "/tmp/bsh"
"#;

    /// A workspace file as an older build wrote it: the model pair is legacy
    /// INPUT now, so this fixture doubles as the "an old file still parses"
    /// case. The pair must not become a fallback.
    const WORKSPACE: &str = r#"
[general]
provider = "nvidia"
model = "glm"

[agent]
temperature = 0.0
mcp_servers = [
  { name = "shared", url = "local" },
  { name = "only-local", url = "l" },
]
"#;

    fn global() -> GlobalSettings {
        GlobalSettings::from_toml(GLOBAL).expect("the global fixture parses")
    }

    fn workspace() -> WorkspaceSettings {
        WorkspaceSettings::from_toml(WORKSPACE).expect("the workspace fixture parses")
    }

    fn bare_ids() -> Vec<String> {
        global().preset_ids()
    }

    fn entry() -> WorkspaceRef {
        let g = global();
        g.workspaces.first().cloned().expect("the registry entry")
    }

    /// The choice one session carries into resolution.
    fn choice(provider: &str, model: &str) -> SessionChoice {
        SessionChoice {
            model: Some(ModelRef {
                provider: provider.to_string(),
                model: model.to_string(),
            }),
            preset: None,
            ..Default::default()
        }
    }

    fn bare() -> Resolution {
        resolve(
            &global(),
            &workspace(),
            Some(&entry()),
            &choice("nvidia", "glm"),
        )
    }

    #[test]
    fn a_legacy_workspace_pair_is_not_a_fallback() {
        // The fixture still carries provider/model under [general], which an
        // older build wrote. They parse, and they select NOTHING.
        let r = resolve(
            &global(),
            &workspace(),
            Some(&entry()),
            &SessionChoice::default(),
        );
        assert_eq!(
            r.model,
            ModelChoice::Unchosen,
            "the retired workspace selection must not choose a model"
        );
        assert_eq!(r.model.refusal(), Some(Refusal::NoModel));
    }

    #[test]
    fn the_sessions_choice_resolves_against_the_global_tree() {
        let r = resolve(
            &global(),
            &workspace(),
            Some(&entry()),
            &choice("nvidia", "kimi"),
        );
        let ModelChoice::Found { connection, .. } = &r.model else {
            panic!("the session's choice resolves");
        };
        assert_eq!(
            connection.model, "nvidia/moonshotai/kimi-k3",
            "the connection carries the API id, not the nickname"
        );
        assert_eq!(
            connection.base_url, "http://127.0.0.1:11436/v1",
            "the connection comes from the provider, not the leaf"
        );
    }

    /// The machine default resolves a session that names none, and a session
    /// that picked one keeps its own choice.
    #[test]
    fn the_global_default_fills_a_session_that_names_none() {
        let mut g = global();
        g.default_model = Some(ModelRef {
            provider: "nvidia".to_string(),
            model: "glm".to_string(),
        });

        let r = resolve(&g, &workspace(), Some(&entry()), &SessionChoice::default());
        let ModelChoice::Found {
            reference,
            connection,
        } = &r.model
        else {
            panic!("the default resolves: {:?}", r.model);
        };
        assert_eq!(reference.model, "glm");
        assert_eq!(
            connection.model, "nvidia/z-ai/glm-5.3-flash",
            "the connection carries the default's API id"
        );
        assert!(r.model.refusal().is_none(), "the turn is sendable");

        // A session that picked one is not overridden by the default.
        let picked = resolve(&g, &workspace(), Some(&entry()), &choice("nvidia", "kimi"));
        assert_eq!(
            picked
                .model
                .reference()
                .map(|reference| reference.model.as_str()),
            Some("kimi")
        );
    }

    /// A default that no longer resolves is reported, never silently replaced.
    #[test]
    fn a_stale_default_is_a_missing_model() {
        let mut g = global();
        let stale = ModelRef {
            provider: "nvidia".to_string(),
            model: "retired".to_string(),
        };
        g.default_model = Some(stale.clone());
        let r = resolve(&g, &workspace(), Some(&entry()), &SessionChoice::default());
        assert_eq!(
            r.model,
            ModelChoice::Missing {
                reference: stale.clone()
            }
        );
        assert_eq!(r.model.refusal(), Some(Refusal::UnknownModel(stale)));
    }

    #[test]
    fn no_model_anywhere_is_unchosen_and_refuses() {
        let empty = WorkspaceSettings::from_toml("").expect("parses");
        let r = resolve(&global(), &empty, Some(&entry()), &SessionChoice::default());
        assert_eq!(r.model, ModelChoice::Unchosen);
        assert_eq!(r.model.refusal(), Some(Refusal::NoModel));
        assert!(r.model.connection().is_none());
    }

    #[test]
    fn a_name_that_no_longer_resolves_is_reported_and_never_replaced() {
        let chosen = ModelRef {
            provider: "nvidia".to_string(),
            model: "retired".to_string(),
        };
        let r = resolve(
            &global(),
            &workspace(),
            Some(&entry()),
            &SessionChoice {
                model: Some(chosen.clone()),
                preset: None,
                ..Default::default()
            },
        );
        assert_eq!(
            r.model,
            ModelChoice::Missing {
                reference: chosen.clone(),
            },
            "the reader is told what it wanted, not quietly given something else"
        );
        assert_eq!(r.model.refusal(), Some(Refusal::UnknownModel(chosen)));
        assert!(
            r.model.connection().is_none(),
            "an unresolvable model must not yield a connection"
        );
    }

    #[test]
    fn a_zero_temperature_survives_resolution() {
        let r = bare();
        assert_eq!(
            r.temperature,
            Some(0.0),
            "0.0 is greedy decoding, which is why it is not an absence"
        );
        assert_eq!(r.max_tokens, None, "an absent cap stays absent");
    }

    /// A leaf that declares its own output cap is describing the model, so an
    /// absent workspace cap takes that number instead of the coding default.
    /// The reader's own value still wins: it is an instruction about THIS
    /// project, not a fact about the model.
    #[test]
    fn a_declared_output_cap_fills_an_absent_workspace_cap() {
        let mut g = global();
        g.providers
            .get_mut("nvidia")
            .expect("the fixture provider")
            .models
            .get_mut("glm")
            .expect("the fixture model")
            .max_tokens = Some(8192);

        let r = resolve(&g, &workspace(), Some(&entry()), &choice("nvidia", "glm"));
        assert_eq!(
            r.max_tokens,
            Some(8192),
            "the model's own cap is what an absent workspace cap resolves to"
        );

        let wanted = WorkspaceSettings::from_toml("[agent]\nmax_tokens = 2048\n").expect("parses");
        let r = resolve(&g, &wanted, Some(&entry()), &choice("nvidia", "glm"));
        assert_eq!(
            r.max_tokens,
            Some(2048),
            "the project's own number beats the model's note"
        );
    }

    /// A recognisable model id supplies its window, a model leaf overrides it,
    /// a zero workspace budget disables compaction, and an unrecognised model
    /// falls back to the workspace budget.
    #[test]
    fn a_context_window_is_declared_detected_or_overridden() {
        let mut g = global();
        g.providers
            .get_mut("nvidia")
            .expect("the fixture provider")
            .models
            .get_mut("glm")
            .expect("the fixture model")
            .model = "nvidia/z-ai/glm-5.3-flash".to_string();
        assert_eq!(
            resolve(&g, &workspace(), Some(&entry()), &choice("nvidia", "glm")).context_budget,
            1_048_576,
            "the model id's family supplies the window"
        );

        let unknown =
            WorkspaceSettings::from_toml("[agent]\ncontext_budget = 65_536\n").expect("parses");
        g.providers
            .get_mut("nvidia")
            .expect("the fixture provider")
            .models
            .get_mut("glm")
            .expect("the fixture model")
            .model = "local/unknown-model".to_string();
        assert_eq!(
            resolve(&g, &unknown, Some(&entry()), &choice("nvidia", "glm")).context_budget,
            65_536,
            "an unrecognised model falls back to the workspace budget"
        );
        let disabled =
            WorkspaceSettings::from_toml("[agent]\ncontext_budget = 0\n").expect("parses");
        assert_eq!(
            resolve(&g, &disabled, Some(&entry()), &choice("nvidia", "glm")).context_budget,
            0,
            "zero workspace budget keeps compaction disabled"
        );

        g.providers
            .get_mut("nvidia")
            .expect("the fixture provider")
            .models
            .get_mut("glm")
            .expect("the fixture model")
            .context_window = Some(32_768);
        g.providers
            .get_mut("nvidia")
            .expect("the fixture provider")
            .models
            .get_mut("glm")
            .expect("the fixture model")
            .auto_compact_threshold = Some(20_000);
        let r = resolve(&g, &workspace(), Some(&entry()), &choice("nvidia", "glm"));
        assert_eq!(r.context_budget, 32_768);
        assert_eq!(r.auto_compact_threshold, Some(20_000));

        assert_eq!(r.auto_compact_threshold, Some(20_000));
    }

    /// Zero is not an output cap: no provider accepts `max_tokens: 0`, so the
    /// field's zero reads as "unset" at both levels rather than reaching the
    /// wire as a rejected request.
    #[test]
    fn a_zero_output_cap_is_not_a_cap() {
        let zero = WorkspaceSettings::from_toml("[agent]\nmax_tokens = 0\n").expect("parses");
        let r = resolve(&global(), &zero, Some(&entry()), &choice("nvidia", "glm"));
        assert_eq!(r.max_tokens, None, "an absent cap, not a cap of zero");

        let mut g = global();
        g.providers
            .get_mut("nvidia")
            .expect("the fixture provider")
            .models
            .get_mut("glm")
            .expect("the fixture model")
            .max_tokens = Some(8192);
        let r = resolve(&g, &zero, Some(&entry()), &choice("nvidia", "glm"));
        assert_eq!(
            r.max_tokens,
            Some(8192),
            "a zero in the workspace does not hide the model's own cap"
        );
    }

    /// A temperature that is not a finite number is no sampling value at all:
    /// it cannot be serialized onto the wire, so it resolves as "no opinion"
    /// and the coding default is used instead.
    #[test]
    fn a_non_finite_temperature_is_no_opinion() {
        let broken = WorkspaceSettings::from_toml("[agent]\ntemperature = nan\n").expect("parses");
        let r = resolve(&global(), &broken, Some(&entry()), &choice("nvidia", "glm"));
        assert_eq!(r.temperature, None);
    }

    #[test]
    fn the_model_node_declares_an_effort_the_workspace_may_override() {
        assert_eq!(bare().reasoning_effort.as_deref(), Some("high"));

        let text = "[general]\nprovider = \"nvidia\"\nmodel = \"glm\"\n\n[agent]\nreasoning_effort = \"low\"\n";
        let overridden = WorkspaceSettings::from_toml(text).expect("parses");
        let r = resolve(
            &global(),
            &overridden,
            Some(&entry()),
            &choice("nvidia", "glm"),
        );
        assert_eq!(
            r.reasoning_effort.as_deref(),
            Some("low"),
            "the workspace's intent for this project beats the model's own note"
        );
    }

    #[test]
    fn mcp_lists_merge_and_the_workspace_wins_by_name() {
        let r = bare();
        let names: Vec<&str> = r
            .mcp_servers
            .iter()
            .filter_map(|s| s.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(
            names,
            vec!["shared", "only-global", "only-local"],
            "the global order survives, a collision is replaced in place, and the \
             workspace's own additions land last"
        );
        assert_eq!(r.mcp_servers[0]["url"], "local");
        assert_eq!(r.mcp_servers[1]["url"], "g");
    }

    #[test]
    fn an_unnamed_mcp_entry_is_appended_rather_than_dropped() {
        let named = vec![serde_json::json!({ "name": "a", "url": "1" })];
        let anonymous = vec![serde_json::json!({ "url": "2" })];
        let merged = merge_mcp(&named, &anonymous);
        assert_eq!(merged.len(), 2, "a server with no name cannot be matched");
    }

    /// A scratch directory no other test shares, removed on the way in.
    fn scratch(label: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/bsh-skill-tests")
            .join(format!("{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// Write one skill directory: \`<root>/<name>/SKILL.md\` with frontmatter.
    fn write_skill(root: &std::path::Path, name: &str, description: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("the skill directory");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\nBody of {name}.\n"),
        )
        .expect("the skill manifest");
    }

    /// A global tree with two sources, \`first\` then \`second\`.
    fn two_sources(first: &std::path::Path, second: &std::path::Path) -> GlobalSettings {
        let mut built = GlobalSettings::from_toml("").expect("parses");
        built.set_skill_sources(vec![
            SkillSource {
                name: "First".to_string(),
                path: first.to_string_lossy().to_string(),
                enabled: true,
            },
            SkillSource {
                name: "Second".to_string(),
                path: second.to_string_lossy().to_string(),
                enabled: true,
            },
        ]);
        built
    }

    /// The first source wins a name collision, and the shadowed copy does not
    /// appear twice.
    #[test]
    fn the_first_source_wins_a_skill_name_collision() {
        let first = scratch("dedupe-first");
        let second = scratch("dedupe-second");
        write_skill(&first, "shared", "from the first source");
        write_skill(&second, "shared", "from the second source");
        write_skill(&second, "only-second", "unique to the second");

        let global = two_sources(&first, &second);
        let empty = WorkspaceSettings::from_toml("").expect("parses");
        let (sources, skills) = discover_skills(&global, &empty, &[]);

        assert_eq!(skills.len(), 2, "the shadowed copy is not listed twice");
        let shared = skills
            .iter()
            .find(|skill| skill.name == "shared")
            .expect("the shared name");
        assert_eq!(
            shared.description, "from the first source",
            "the FIRST source in order wins, not the last scanned"
        );
        assert_eq!(shared.source, "First");
        assert_eq!(
            sources[0].count, 1,
            "the winner counts it; the loser does not"
        );
        assert_eq!(sources[1].count, 1, "the second keeps only its unique name");
    }

    /// A source the reader switched off contributes nothing, and its skills are
    /// absent rather than merely marked.
    #[test]
    fn a_disabled_source_contributes_no_skills() {
        let first = scratch("off-first");
        let second = scratch("off-second");
        write_skill(&first, "a", "one");
        write_skill(&second, "b", "two");

        let mut global = two_sources(&first, &second);
        global.skill_sources[0].enabled = false;
        let empty = WorkspaceSettings::from_toml("").expect("parses");
        let (sources, skills) = discover_skills(&global, &empty, &[]);

        assert!(!sources[0].enabled, "the flag survives the scan");
        assert_eq!(sources[0].count, 0, "a switched-off source holds nothing");
        assert!(
            skills.iter().all(|skill| skill.source != "First"),
            "the disabled source's skills are absent, not just flagged: {skills:?}"
        );
        assert_eq!(skills.len(), 1);
    }

    /// A disabled skill is listed with \`enabled: false\` so the pane can switch it
    /// back on, while \`enabled_skills\` - what a build reads - drops it.
    #[test]
    fn a_disabled_skill_is_listed_but_not_buildable() {
        let first = scratch("off-skill");
        write_skill(&first, "keep", "kept");
        write_skill(&first, "off", "switched off");

        let global = two_sources(&first, &scratch("off-skill-empty"));
        let empty = WorkspaceSettings::from_toml("").expect("parses");
        let (_, skills) = discover_skills(&global, &empty, &["off".to_string()]);

        let off = skills
            .iter()
            .find(|skill| skill.name == "off")
            .expect("the switched-off skill is still listed, so it can come back");
        assert!(!off.enabled, "and it reads as off");
        let (sources, _) = discover_skills(&global, &empty, &["off".to_string()]);
        assert_eq!(
            sources
                .iter()
                .find(|source| source.name == "First")
                .map(|source| source.count),
            Some(2),
            "the source still counts it: it is discovered, just not registered"
        );
    }

    /// A source whose directory is absent is reported as absent and creates
    /// nothing on disk: a pane that opened \`~/.codex\` into existence would be a
    /// side effect nobody asked for.
    #[test]
    fn a_missing_directory_is_not_a_source_and_is_not_created() {
        let missing = scratch("absent-parent").join("never-there");
        let mut global = GlobalSettings::from_toml("").expect("parses");
        global.set_skill_sources(vec![SkillSource {
            name: "Codex".to_string(),
            path: missing.to_string_lossy().to_string(),
            enabled: true,
        }]);
        let empty = WorkspaceSettings::from_toml("").expect("parses");
        let (sources, skills) = discover_skills(&global, &empty, &[]);

        assert_eq!(sources.len(), 1, "it is listed, so the reader sees the row");
        assert!(!sources[0].exists, "and it says the directory is not there");
        assert!(skills.is_empty());
        assert!(
            !missing.exists(),
            "discovery must not create the directory it looked for"
        );
    }

    /// A file that still carries the retired single directory parses, and its
    /// value becomes ONE source - first, because it is what that build scanned.
    #[test]
    fn an_old_single_dir_settings_file_migrates_to_the_list() {
        let legacy = GlobalSettings::from_toml("skills_dir = \"/tmp/legacy-skills\"\n")
            .expect("an old file still parses");
        assert_eq!(
            legacy.skills_dir.as_deref(),
            Some("/tmp/legacy-skills"),
            "the retired field is still read"
        );
        let sources = legacy.skill_sources();
        assert_eq!(
            sources[0].path, "/tmp/legacy-skills",
            "the migrated directory LEADS: it is what the old build was scanning"
        );
        assert!(sources[0].enabled);
        assert!(
            sources.iter().any(|source| source.path == "~/.bos/skills"),
            "and the executor defaults are kept beside it rather than replacing it"
        );

        // Once the pane saves, the retired field is cleared so it cannot seed the
        // list a second time on the next read.
        let mut migrated = legacy;
        migrated.set_skill_sources(sources);
        assert!(migrated.skills_dir.is_none());
        let text = migrated.to_toml().expect("renders");
        assert!(
            !text.contains("skills_dir"),
            "the retired field is not written back: {text}"
        );
        assert!(text.contains("legacy-skills"));
    }

    /// A file with no \`skills_dir\` and no sources falls back to the executor
    /// defaults, always leading with the framework directory this build owns.
    #[test]
    fn a_fresh_install_offers_the_framework_directory_first() {
        let fresh = GlobalSettings::from_toml("").expect("parses");
        let sources = fresh.skill_sources();
        assert!(
            !sources.is_empty(),
            "a fresh install still knows where skills would go"
        );
        assert_eq!(
            sources[0].path, "~/.bos/skills",
            "the framework directory is the one this build owns, so it leads"
        );
    }

    /// The workspace's own directory is the most specific answer, so it is
    /// prepended and a build sees it before every global source.
    #[test]
    fn the_workspace_directory_leads_the_sources() {
        let own =
            WorkspaceSettings::from_toml("[agent]\nskills_dir = \"/tmp/mine\"\n").expect("parses");
        let global = GlobalSettings::from_toml("").expect("parses");
        let (sources, _) = discover_skills(&global, &own, &[]);
        assert_eq!(
            sources[0].path, "/tmp/mine",
            "the project's own directory outranks the machine's"
        );
    }

    /// The same directory named twice is ONE source: the pane would otherwise
    /// draw the same path on two cards and count its skills twice.
    #[test]
    fn a_directory_named_twice_is_one_source() {
        let own = WorkspaceSettings::from_toml("[agent]\nskills_dir = \"~/.bos/skills\"\n")
            .expect("parses");
        let global = GlobalSettings::from_toml("").expect("parses");
        let (sources, _) = discover_skills(&global, &own, &[]);
        assert_eq!(
            sources
                .iter()
                .filter(|source| source.path == "~/.bos/skills")
                .count(),
            1,
            "the workspace's copy folds into the global one, it does not double it"
        );
    }

    #[test]
    fn a_session_that_names_no_preset_takes_the_user_default() {
        let r = bare();
        assert_eq!(r.preset_id.as_deref(), Some("standard"));
        assert_eq!(
            r.plugins,
            vec![
                "shell",
                "files",
                "plan",
                "schedule",
                "federation",
                "surface"
            ],
            "the shipped standard preset mounts the core bundles, scheduling, federation and surfaces"
        );
        assert!(r.refusal().is_none());
    }

    /// The master switch removes EVERY preset contribution while keeping the
    /// selection, and turning it back on restores the same preset with the same
    /// facts. A read-only preset capping a workspace-write session is the cap
    /// the switch lifts, asserted so "no preset" is proven on the widening axis.
    #[test]
    fn turning_presets_off_resolves_no_preset_and_restores_the_selection() {
        let mut global = global();
        // Every kind of contribution the build reads, so the probe covers the
        // fields rather than only the id.
        global.presets.insert(
            "guarded".to_string(),
            Preset {
                permission: Some("read-only".to_string()),
                read: Some(vec![".".to_string()]),
                write: Some(Vec::new()),
                deny: vec![".env".to_string()],
                egress: Some(Vec::new()),
                web_search: Some(false),
                tools: Some(vec!["read_file".to_string()]),
                plugins: vec!["files".to_string()],
                builtin_policy: vec!["no-shell".to_string()],
                policy_mode: Some(PolicyMode::Required),
                system_prompt: Some("guarded".to_string()),
                ..Preset::default()
            },
        );
        let ws = workspace();
        // The provider/model pair resolves, so no model refusal can mask the
        // preset assertions below.
        let mut session_choice = choice("nvidia", "glm");
        session_choice.preset = Some("guarded".to_string());
        let on = resolve(&global, &ws, Some(&entry()), &session_choice);
        assert!(!on.presets_disabled);
        assert_eq!(on.preset_id.as_deref(), Some("guarded"));
        assert_eq!(
            on.permission.effective, "read-only",
            "the premise: the preset caps the workspace-write session"
        );

        // Off: nothing of the preset reaches the resolution...
        global.general.presets_enabled = Some(false);
        let off = resolve(&global, &ws, Some(&entry()), &session_choice);
        assert!(off.presets_disabled);
        assert_eq!(off.preset_id, None, "no preset is the authority");
        assert!(off.preset.is_none());
        assert_eq!(
            off.permission.effective, "workspace-write",
            "the session's own mode, with no ceiling above it"
        );
        assert_eq!(off.permission.preset_ceiling, None);
        assert!(off.preset_read.is_none() && off.preset_write.is_none());
        assert!(off.preset_deny.is_empty(), "no deny scope applies");
        assert!(
            off.preset_egress.is_none(),
            "no egress intersection applies"
        );
        assert_eq!(off.preset_web_search, None);
        assert_eq!(off.preset_tools, None);
        assert!(off.preset_builtin_policy.is_empty());
        assert_eq!(off.preset_policy_mode, None);
        assert!(off.preset_policy.is_none());
        assert!(!off.preset_trusted);
        assert!(off.preset_system_prompt.is_none(), "no persona applies");
        assert!(off.plugins.is_empty(), "no bundle switching applies");
        assert!(off.preset_missing.is_none(), "an inert id never refuses");
        assert!(off.refusal().is_none());
        // ...and the selection itself is untouched, which is what restore reads.
        assert_eq!(
            session_choice.preset.as_deref(),
            Some("guarded"),
            "the session's choice is kept while it is inert"
        );
        assert_eq!(global.default_preset, "standard");
        assert_eq!(
            global.preset("guarded").map(|p| p.plugins),
            Some(vec!["files".to_string()])
        );
        // The DEFAULT selection is kept too: a session that names nothing
        // resolves no preset while off, and the default again once on.
        let default_choice = choice("nvidia", "glm");
        let default_off = resolve(&global, &ws, Some(&entry()), &default_choice);
        assert_eq!(default_off.preset_id, None);
        assert!(default_off.plugins.is_empty());

        // On again: the same preset, with the same effective facts.
        global.general.presets_enabled = None;
        let back = resolve(&global, &ws, Some(&entry()), &session_choice);
        assert!(!back.presets_disabled);
        assert_eq!(back.preset_id.as_deref(), Some("guarded"));
        assert_eq!(back.permission.effective, on.permission.effective);
        assert_eq!(back.preset_permission, on.preset_permission);
        assert_eq!(back.preset_read, on.preset_read);
        assert_eq!(back.preset_write, on.preset_write);
        assert_eq!(back.preset_deny, on.preset_deny);
        assert_eq!(back.preset_egress, on.preset_egress);
        assert_eq!(back.preset_builtin_policy, on.preset_builtin_policy);
        assert_eq!(back.plugins, on.plugins);
        assert_eq!(back.preset_system_prompt, on.preset_system_prompt);
        // Both retained selections are restored: the session's own preset for a
        // session that names one, and the global default for one that does not.
        let default_back = resolve(&global, &ws, Some(&entry()), &default_choice);
        assert_eq!(default_back.preset_id.as_deref(), Some("standard"));
        assert_eq!(
            default_back.plugins,
            vec![
                "shell".to_string(),
                "files".to_string(),
                "plan".to_string(),
                "schedule".to_string(),
                "federation".to_string(),
                "surface".to_string()
            ],
            "the DEFAULT preset is restored as well, not silently cleared"
        );
    }

    /// The complete flag follows the persona IN FORCE: the same document the
    /// prompt comes from owns the flag, and a blank preset persona is no
    /// persona at all.
    #[test]
    fn the_complete_flag_follows_the_persona_in_force() {
        use crate::settings::global::Preset;

        let mut g = global();
        let mut ws = workspace();
        ws.agent.system_prompt = "workspace persona".to_string();
        ws.agent.complete = true;
        let session = choice("nvidia", "glm");

        // No preset persona: the workspace owns the text and the flag.
        let r = resolve(&g, &ws, Some(&entry()), &session);
        assert_eq!(r.preset_system_prompt, None);
        assert_eq!(r.system_prompt, "workspace persona");
        assert!(r.persona_complete);

        // A preset persona saying `complete = false` OWNS the flag: the
        // workspace's on describes a different prompt and must not carry over.
        g.presets.insert(
            "slot".to_string(),
            Preset {
                system_prompt: Some("preset persona".to_string()),
                complete: false,
                ..Preset::default()
            },
        );
        g.default_preset = "slot".to_string();
        let r = resolve(&g, &ws, Some(&entry()), &session);
        assert_eq!(r.preset_system_prompt.as_deref(), Some("preset persona"));
        assert!(
            !r.persona_complete,
            "the workspace flag does not describe the preset persona"
        );

        // The same preset saying `complete = true`: on.
        g.presets.get_mut("slot").expect("the preset").complete = true;
        let r = resolve(&g, &ws, Some(&entry()), &session);
        assert!(r.persona_complete);

        // A BLANK preset persona is no persona: the workspace prompt and its
        // own flag stay in force instead of being blanked out.
        g.presets.get_mut("slot").unwrap().system_prompt = Some("   ".to_string());
        let r = resolve(&g, &ws, Some(&entry()), &session);
        assert_eq!(r.preset_system_prompt, None, "blank is not a persona");
        assert_eq!(r.system_prompt, "workspace persona");
        assert!(
            r.persona_complete,
            "the workspace flag still describes its persona"
        );

        // Presets off: neither the preset persona nor its flag applies.
        g.presets.get_mut("slot").unwrap().system_prompt = Some("preset persona".to_string());
        g.presets.get_mut("slot").unwrap().complete = true;
        g.general.presets_enabled = Some(false);
        let r = resolve(&g, &ws, Some(&entry()), &session);
        assert_eq!(r.preset_system_prompt, None);
        assert!(r.persona_complete, "the workspace arm is the only one left");
    }

    /// A preset that forced heel under a full-access session no longer forces
    /// it once presets are off: the sandbox arm is a preset contribution like
    /// every other one, and the session's own mode decides again.
    #[test]
    fn a_disabled_heel_preset_no_longer_confines_the_shell() {
        let mut global = global();
        global.presets.insert(
            "heel".to_string(),
            Preset {
                permission: Some("danger-full-access".to_string()),
                sandbox: Some(SandboxChoice::Heel),
                plugins: vec!["shell".to_string(), "files".to_string()],
                ..Preset::default()
            },
        );
        let mut ws = workspace();
        ws.agent.permission = "danger-full-access".to_string();
        let mut choice = choice("nvidia", "glm");
        choice.preset = Some("heel".to_string());
        let on = resolve(&global, &ws, Some(&entry()), &choice);
        assert!(
            on.sandbox.heel,
            "heel confines even at full access, which is why it is a restriction"
        );
        assert_eq!(on.permission.effective, "danger-full-access");

        global.general.presets_enabled = Some(false);
        let off = resolve(&global, &ws, Some(&entry()), &choice);
        assert!(
            !off.sandbox.heel,
            "with no preset, full access releases the shell exactly as it always does"
        );
        assert!(
            !off.sandbox.off_by_preset,
            "and no preset released it either"
        );
        assert_eq!(off.permission.effective, "danger-full-access");
        assert!(off.preset_builtin_policy.is_empty());
    }

    #[test]
    fn a_declaration_replaces_the_shipped_preset_outright() {
        let text = "[presets.standard]\nplugins = [\"shell\"]\n";
        let declared = GlobalSettings::from_toml(text).expect("parses");
        let empty = WorkspaceSettings::from_toml("").expect("parses");
        let r = resolve(&declared, &empty, None, &SessionChoice::default());
        assert_eq!(
            r.plugins,
            vec!["shell"],
            "an override replaces the complete child list; it must NOT merge with \
             the shipped one, or a user could never remove a plugin"
        );
    }

    #[test]
    fn the_sessions_preset_beats_the_user_default() {
        let r = resolve(
            &global(),
            &workspace(),
            Some(&entry()),
            &SessionChoice {
                model: None,
                preset: Some("tight".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(r.preset_id.as_deref(), Some("tight"));
        assert_eq!(r.plugins, vec!["shell"]);
    }

    #[test]
    fn an_empty_plugin_list_mounts_nothing() {
        let r = resolve(
            &global(),
            &workspace(),
            Some(&entry()),
            &SessionChoice {
                model: None,
                preset: Some("minimal".to_string()),
                ..Default::default()
            },
        );
        assert!(
            r.plugins.is_empty(),
            "an empty list is a composition of nothing, not a request for defaults"
        );
    }

    #[test]
    fn a_preset_nothing_defines_refuses_the_turn() {
        let r = resolve(
            &global(),
            &workspace(),
            Some(&entry()),
            &SessionChoice {
                model: None,
                preset: Some("gone".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(r.preset_missing.as_deref(), Some("gone"));
        assert!(r.preset.is_none());
        assert!(r.plugins.is_empty());
        assert_eq!(
            r.refusal(),
            Some(Refusal::UnknownPreset("gone".to_string())),
            "the reference rejects a missing definition rather than falling back"
        );
    }

    #[test]
    fn the_roster_lists_shipped_and_declared_presets() {
        let mut ids = bare_ids();
        ids.sort();
        assert_eq!(
            ids,
            vec!["creator", "federation", "read-only", "standard", "tight"],
            "the roster carries what the binary ships plus what was declared"
        );
        assert!(
            !ids.iter().any(|id| id == "cordis"),
            "Cordis has no backing here and is not a roster row"
        );
    }

    #[test]
    fn a_declared_preset_that_publishes_a_name_owns_its_copy() {
        let text = "[presets.mine]\nname = \"Mine\"\nplugins = []\n";
        let declared = GlobalSettings::from_toml(text).expect("parses");
        assert_eq!(
            declared.preset("mine").and_then(|p| p.name),
            Some("Mine".to_string()),
            "user-authored metadata is never translated"
        );
        assert_eq!(
            declared.preset("standard").and_then(|p| p.name),
            None,
            "a shipped preset publishes no name: the dictionaries carry its copy"
        );
    }

    #[test]
    fn the_workspace_identity_comes_from_the_registry() {
        let r = bare();
        assert_eq!(r.name, "bsh");
        assert_eq!(r.root, "/tmp/bsh");
    }

    #[test]
    fn machine_preferences_come_from_the_global_file() {
        let r = bare();
        assert_eq!(r.lang, "zh");
        assert_eq!(r.transcript_view, TranscriptPolicy::resolve("standard"));
    }

    /// The one minimum: a ceiling below the request wins, a ceiling at or above
    /// it does not, and the reduction names its cause.
    #[test]
    fn the_permission_resolution_is_the_minimum() {
        let none = PermissionResolution::resolve("workspace-write", None);
        assert_eq!(none.effective, "workspace-write");
        assert!(none.reduced_by.is_none(), "no ceiling reduces nothing");

        let capped = PermissionResolution::resolve("danger-full-access", Some("read-only"));
        assert_eq!(capped.requested, "danger-full-access");
        assert_eq!(capped.preset_ceiling.as_deref(), Some("read-only"));
        assert_eq!(capped.effective, "read-only");
        assert_eq!(capped.reduced_by.as_deref(), Some("read-only"));

        let slack = PermissionResolution::resolve("read-only", Some("danger-full-access"));
        assert_eq!(
            slack.effective, "read-only",
            "a higher ceiling cannot widen the session"
        );
        assert!(slack.reduced_by.is_none());

        let typo = PermissionResolution::resolve("typo", None);
        assert_eq!(
            typo.effective, "read-only",
            "an unknown mode fails closed instead of reaching a writable arm"
        );
        assert_eq!(typo.requested, "typo", "while the stored value is visible");
    }

    /// The sandbox table, both directions and the guard.
    #[test]
    fn the_sandbox_resolution_is_a_ceiling_not_a_grant() {
        let rows = [
            (None, None, "workspace-write", true, false, None),
            (None, None, "danger-full-access", false, false, None),
            (
                Some(SandboxChoice::Heel),
                Some("danger-full-access"),
                "danger-full-access",
                true,
                false,
                None,
            ),
            (
                Some(SandboxChoice::Off),
                Some("danger-full-access"),
                "danger-full-access",
                false,
                true,
                None,
            ),
            (
                Some(SandboxChoice::Off),
                Some("workspace-write"),
                "workspace-write",
                true,
                false,
                Some(PRESET_SANDBOX_WIDENS),
            ),
            (
                Some(SandboxChoice::Off),
                Some("read-only"),
                "read-only",
                true,
                false,
                Some(PRESET_SANDBOX_WIDENS),
            ),
            (
                Some(SandboxChoice::Off),
                None,
                "danger-full-access",
                true,
                false,
                Some(PRESET_SANDBOX_WIDENS),
            ),
            (
                Some(SandboxChoice::Off),
                Some("danger-full-access"),
                "workspace-write",
                true,
                false,
                Some(PRESET_SANDBOX_WIDENS),
            ),
        ];
        for (declared, ceiling, effective_permission, heel, off_by_preset, refusal) in rows {
            let resolved =
                SandboxResolution::resolve(true, declared, ceiling, effective_permission);
            assert_eq!(
                resolved.heel, heel,
                "heel for declared={declared:?} ceiling={ceiling:?} effective={effective_permission}"
            );
            assert_eq!(resolved.off_by_preset, off_by_preset);
            assert!(!resolved.off_by_settings, "the switch is on in this table");
            assert_eq!(resolved.refusal, refusal);
            assert!(
                resolved.heel || resolved.off_by_preset || resolved.declared.is_none(),
                "a preset's explicit off must resolve to heel when refused"
            );
        }
    }

    /// The master switch is the FIRST input and it outranks every preset arm.
    #[test]
    fn the_sandbox_switch_overrides_every_preset_arm() {
        let none: Option<SandboxChoice> = None;
        // Every declaration that would otherwise confine, at the tier that
        // confines by itself: the switch removes it and says so.
        for declared in [none, Some(SandboxChoice::Heel)] {
            let on = SandboxResolution::resolve(true, declared, None, "workspace-write");
            let off = SandboxResolution::resolve(false, declared, None, "workspace-write");
            assert!(
                on.heel,
                "{declared:?}: the premise, workspace-write confines"
            );
            assert!(!off.heel, "{declared:?}: the switch turns heel off");
            assert!(!off.off_by_preset, "{declared:?}: and no preset did it");
            assert!(
                off.off_by_settings,
                "{declared:?}: the switch is what removed it"
            );
            assert_eq!(
                sandbox_off_reason(&off),
                Some(agent::tools::bash::SANDBOX_SETTINGS_OFF_REASON),
                "{declared:?}: exactly one reason, and it names the switch"
            );
            assert_eq!(
                off.refusal, None,
                "{declared:?}: the switch refuses no declaration"
            );
        }

        // A preset's own `none` was ALREADY unconfined: the switch changes
        // nothing there, so the preset keeps the attribution.
        let preset_off = SandboxResolution::resolve(
            false,
            Some(SandboxChoice::Off),
            Some("danger-full-access"),
            "danger-full-access",
        );
        assert!(!preset_off.heel);
        assert!(preset_off.off_by_preset);
        assert!(
            !preset_off.off_by_settings,
            "the switch did not release this one"
        );
        assert_eq!(
            sandbox_off_reason(&preset_off),
            Some(agent::tools::bash::PRESET_SANDBOX_OFF_REASON)
        );

        // A heel preset under full access: the switch overrides the arm, and
        // the override is visible as its own fact.
        let heel = Some(SandboxChoice::Heel);
        let on = SandboxResolution::resolve(
            true,
            heel,
            Some("danger-full-access"),
            "danger-full-access",
        );
        let off = SandboxResolution::resolve(
            false,
            heel,
            Some("danger-full-access"),
            "danger-full-access",
        );
        assert!(on.heel, "the premise: heel confines even at full access");
        assert!(!on.overrides_preset(), "nothing is overridden while on");
        assert!(!off.heel);
        assert!(off.overrides_preset(), "the preset's arm is overridden");
        assert_eq!(
            sandbox_off_reason(&off),
            Some(agent::tools::bash::SANDBOX_SETTINGS_OFF_REASON)
        );

        // Full access with no heel preset: the permission had already released
        // the shell, so the switch changed nothing and must not claim it.
        let released = SandboxResolution::resolve(false, None, None, "danger-full-access");
        assert!(!released.heel);
        assert!(
            !released.off_by_settings,
            "no false attribution: the release is the permission's"
        );
        assert!(
            sandbox_off_reason(&released).is_none(),
            "the tool reports the release itself"
        );
        assert!(!released.overrides_preset());

        // The widening guard is a statement about the DECLARATION and survives
        // the switch: a refused arm stays refused, and heel resolves off.
        let refused = SandboxResolution::resolve(
            false,
            Some(SandboxChoice::Off),
            Some("workspace-write"),
            "workspace-write",
        );
        assert_eq!(refused.refusal, Some(PRESET_SANDBOX_WIDENS));
        assert!(!refused.heel);
        assert!(refused.off_by_settings);
    }
}
