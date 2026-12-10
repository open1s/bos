//! The per-workspace settings file: how the agent runs in one directory.
//!
//! `<root>/.bsh/settings/settings.toml`. Everything the agent's behaviour
//! depends on lives here, because it is a property of the project rather than
//! of the machine. See `docs/bsh-settings-spec.md`.
//!
//! Absent is not the same as a value. Every inheritable field is an `Option`,
//! so `temperature = 0.0` means greedy decoding rather than "inherit" - the
//! sentinel scheme the previous flat file used is gone.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::global::{ModelRef, SettingsError};

/// The per-workspace settings file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceSettings {
    /// Format version; each file versions independently.
    pub(crate) schema_version: u32,
    /// The workspace's own facts: the session it last had open.
    pub(crate) general: WorkspaceGeneral,
    /// How the agent is configured here.
    pub(crate) agent: AgentSection,
    /// What is switched off here.
    pub(crate) disabled: Disabled,
}

/// The workspace's own facts.
///
/// Neither a model nor a session identity belongs here: a model is chosen per
/// session, and which session is on screen is the window's state (several
/// sessions can run at once). What stays here is the workspace's agent
/// configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceGeneral {
    /// A provider id an older build wrote here, when the model was a workspace
    /// setting rather than a session one.
    ///
    /// Deserialize-only, the same shape as `Provider::legacy_api_key`: a file
    /// that still carries it parses, it is read once to seed the session that
    /// was open, and nothing ever writes it again.
    #[serde(default, rename = "provider", skip_serializing)]
    pub(crate) legacy_provider: String,
    /// The model nickname that accompanied [`Self::legacy_provider`].
    #[serde(default, rename = "model", skip_serializing)]
    pub(crate) legacy_model: String,
    /// The session last open in this workspace, as an older build recorded it.
    ///
    /// Deserialize-only like the model pair above. Which session is on screen
    /// is a WINDOW fact - several sessions can run at once - so it lives on
    /// the global preferences now, and this field only carries an old file's
    /// answer into that preference once.
    #[serde(default, rename = "active_session", skip_serializing)]
    pub(crate) legacy_active_session: String,
}

impl WorkspaceGeneral {
    /// The pair an older file wrote, when it wrote both halves.
    ///
    /// A half-made pair is no selection: it could not resolve, so it is not
    /// migrated onto a session that would then report an unknown name.
    pub(crate) fn legacy_pair(&self) -> Option<ModelRef> {
        let provider = self.legacy_provider.trim();
        let model = self.legacy_model.trim();
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        Some(ModelRef {
            provider: provider.to_string(),
            model: model.to_string(),
        })
    }
}

/// How the agent is configured in this workspace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentSection {
    /// The system prompt.
    pub(crate) system_prompt: String,
    /// Whether [`Self::system_prompt`] is the WHOLE prompt.
    ///
    /// The workspace equivalent of a preset persona's `complete` flag: when
    /// true the prompt is sent as the sole system prompt, with no harness
    /// identity, standing workflow or per-tool guidance around it. Off by
    /// default, because the slot composition is what keeps a workspace prompt
    /// from silently dropping the agent's operating rules.
    pub(crate) complete: bool,
    /// Sampling temperature; absent uses the coding default (0.2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) temperature: Option<f32>,
    /// Reasoning effort; absent inherits the engine's default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<String>,
    /// The permission mode: "read-only", "workspace-write" or
    /// "danger-full-access".
    pub(crate) permission: String,
    /// Register the shell tool.
    pub(crate) bash_enabled: bool,
    /// Register the filesystem tools.
    pub(crate) file_tools_enabled: bool,
    /// Offer the model a hosted web-search tool.
    ///
    /// The provider performs the search, so this registers nothing locally; it
    /// only decides whether the tool is offered, and the engine then requires the
    /// Responses protocol, which is the only one that carries hosted tools.
    pub(crate) web_tools_enabled: bool,
    /// Run one assistant turn's tool calls concurrently.
    pub(crate) parallel_tool_calls: bool,
    /// Removed switch from the thinking-summary feature. Accepted so an
    /// existing workspace file still loads, ignored, and never written back.
    #[serde(default, rename = "thinking_context", skip_serializing)]
    #[allow(dead_code)]
    pub(crate) legacy_thinking_context: Option<bool>,
    /// Attach the file-backed memory store.
    pub(crate) memory_enabled: bool,
    /// Run governed knowledge capture at completed turns (issue #343).
    ///
    /// Off by default: automatic extraction is opt-in governance. Explicit
    /// "remember this" requests are honored whenever memory is enabled,
    /// independent of this switch.
    #[serde(default)]
    pub(crate) memory_capture: bool,
    /// Completion cap; absent takes the model's declared cap, then the coding
    /// default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_tokens: Option<u32>,
    /// Send-side token ceiling; 0 disables compaction.
    pub(crate) context_budget: usize,
    /// The command that verifies a change, when the project's check is not one
    /// of the known runners. A successful run of exactly this command counts
    /// as the round's check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verify_command: Option<String>,
    /// The old ReAct step ceiling.
    ///
    /// Read so a settings file written before the bound was removed still
    /// parses, and never written again: the loop ends when the model stops
    /// asking for tools, so the number cannot cut a healthy turn off. The field
    /// is deliberately not surfaced anywhere - a control for a limit that is not
    /// enforced would be a lying control.
    #[serde(default, skip_serializing)]
    pub(crate) max_steps: usize,
    /// Seconds one LLM request may wait before the loop gives up on it.
    ///
    /// One number bounds both layers a reader can see: the engine's per-call
    /// ceiling and the vendor's idle-socket read guard. A reasoning model or a
    /// gateway that buffers is WORKING, not failing, so the shipped value is
    /// generous; the reader's Stop is what ends a slow turn, in seconds.
    pub(crate) llm_timeout_secs: u64,
    /// Retries after the first attempt when a provider failure is transient.
    ///
    /// Zero turns a rate limit or a dropped connection into a failed turn; 3
    /// keeps the engine's shipped budget.
    pub(crate) llm_max_retries: u32,
    /// Seconds one shell command may run before it is killed.
    pub(crate) shell_timeout_secs: u64,
    /// Retired: the engine keeps every tool result whole. Accepted here so an
    /// existing settings file (which `deny_unknown_fields` would otherwise
    /// reject) still loads; the value is never applied.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    pub(crate) tool_output_cap: usize,
    /// The skill folder, overriding the global one when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) skills_dir: Option<String>,
    /// The memory file, overriding the global one when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) memory_path: Option<String>,
    /// Whether a policy may shape this workspace's requests, and how far
    /// (issue #466).
    ///
    /// `off` (the default) costs nothing and records nothing. `observe` runs
    /// the round and writes a decision without touching the request, so a
    /// reader can see what a policy would do before letting it. `adaptive`
    /// writes the validated values back. `on`/`enabled` mean `adaptive`,
    /// `disabled`/`false` mean `off`; anything else is refused at build time
    /// and stays off, because a typo must never enable a mode that rewrites a
    /// request.
    #[serde(default = "default_generation_policy")]
    pub(crate) generation_policy: String,
    /// MCP servers this workspace adds, merged with the global list.
    pub(crate) mcp_servers: Vec<serde_json::Value>,
}

/// The generation-policy setting a fresh workspace starts on: off.
pub(crate) fn default_generation_policy() -> String {
    "off".to_string()
}

/// The mode a workspace's `generation_policy` value names.
///
/// `None` means the value is not a mode at all. A build refuses it and stays
/// off: the alternative - silently picking a mode - would let a typo turn on
/// request rewriting.
pub(crate) fn generation_policy_mode(value: &str) -> Option<agent::generation::Mode> {
    let value = value.trim().to_ascii_lowercase();
    // The ordinary-language spellings a switch can produce; the canonical
    // names stay owned by `Mode`, so the two can never disagree.
    match value.as_str() {
        "" | "disabled" | "false" | "0" | "none" => return Some(agent::generation::Mode::Off),
        "on" | "enabled" | "true" | "1" => return Some(agent::generation::Mode::Adaptive),
        "shadow" => return Some(agent::generation::Mode::Observe),
        _ => {}
    }
    agent::generation::Mode::from_name(&value)
}

impl Default for AgentSection {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            complete: false,
            temperature: None,
            reasoning_effort: None,
            permission: "workspace-write".to_string(),
            bash_enabled: true,
            file_tools_enabled: true,
            web_tools_enabled: true,
            // Concurrent dispatch is what the prompt already tells the model to
            // ask for ("batch every independent call into one message"), and the
            // reference runs a batch concurrently. Shipping the opposite made
            // the batching rule buy nothing: measured, every call of a batch ran
            // one after another.
            parallel_tool_calls: true,
            legacy_thinking_context: None,
            memory_enabled: true,
            memory_capture: false,
            max_tokens: None,
            // The reply reserve is subtracted from this ceiling before the
            // compaction trigger is computed, so a 32k budget with a 12.8k cap
            // left only ~19k usable and compacted in the middle of a research
            // turn (measured: 86 items folded, 85 s of summarizer). The shipped
            // ceiling has to pay for the reply it reserves. 128k keeps a
            // codebase-sized working set (call paths, types, tests and earlier
            // evidence) alive instead of compacting at half the model window.
            context_budget: 131072,
            verify_command: None,
            max_steps: 0,
            // An hour, not the framework's 60s: a slow provider must be
            // waited out, and Stop is the reader's own cutoff.
            llm_timeout_secs: 3600,
            // The engine's shipped retry budget: three retries after the
            // first attempt, so a transient 429 does not fail a turn.
            llm_max_retries: 3,
            shell_timeout_secs: 300,
            tool_output_cap: 0,
            skills_dir: None,
            memory_path: None,
            generation_policy: default_generation_policy(),
            mcp_servers: Vec::new(),
        }
    }
}

/// What this workspace switches off.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Disabled {
    /// Tool names withheld from the build.
    pub(crate) tools: Vec<String>,
    /// Skill names withheld from the registry.
    pub(crate) skills: Vec<String>,
    /// Installed extensions switched off here. The global inventory decides
    /// what is installed; this only subtracts.
    pub(crate) extensions: Vec<String>,
}

impl WorkspaceSettings {
    /// Parse the workspace settings from TOML text.
    pub(crate) fn from_toml(text: &str) -> Result<Self, SettingsError> {
        toml::from_str(text).map_err(|e| SettingsError::Parse(e.to_string()))
    }

    /// A workspace's settings file, under the workspace it configures.
    ///
    /// Per workspace by construction: the file sits beside the checkout it
    /// configures and carries no credentials (those stay in the global file).
    /// `.bsh` is kept out of version control (`crate::untracked`), so sharing a
    /// configuration with a teammate is the deliberate `git add -f`, never a
    /// side effect of someone else's commit.
    pub(crate) fn path(root: &Path) -> PathBuf {
        root.join(".bsh").join("settings").join("settings.toml")
    }

    /// Read a workspace's settings file, treating absence as a fresh workspace.
    pub(crate) fn load(path: &Path) -> Result<Self, SettingsError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(SettingsError::Io(e.to_string())),
        }
    }

    /// Write a workspace's settings file atomically, creating its directory.
    ///
    /// A sibling temp file is fsynced and renamed over the target, so a crash
    /// mid-write leaves the previous document intact (issue #310).
    pub(crate) fn save(&self, path: &Path) -> Result<(), SettingsError> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| SettingsError::Io("settings path has no parent".to_string()))?;
        std::fs::create_dir_all(parent).map_err(|e| SettingsError::Io(e.to_string()))?;
        let text = self.to_toml()?;
        let tmp = parent.join(format!(
            ".{}.tmp-{}",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "settings".to_string()),
            std::process::id()
        ));
        let result = (|| -> Result<(), SettingsError> {
            std::fs::write(&tmp, &text).map_err(|e| SettingsError::Io(e.to_string()))?;
            std::fs::rename(&tmp, path).map_err(|e| SettingsError::Io(e.to_string()))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Render the workspace settings as TOML.
    ///
    /// A workspace may add MCP servers of its own, and the same rule holds
    /// there: a server's `env` and `headers` are written inside its block, so
    /// position cannot decide which child a proxy belongs to.
    pub(crate) fn to_toml(&self) -> Result<String, SettingsError> {
        toml::to_string_pretty(self)
            .map(|text| super::mcp::inline_server_objects(&text))
            .map_err(|e| SettingsError::Parse(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKED: &str = r#"
schema_version = 1

[general]
provider = "nvidia"
model = "glm-5.3-flash"
active_session = "chat-1"

[agent]
temperature = 0.0
permission = "read-only"

[disabled]
extensions = ["plan"]
"#;

    /// The shipped agent defaults have to pay for the reply they reserve.
    ///
    /// The compaction trigger is `budget - output_reserve - headroom`, so the
    /// reply reservation must leave the prompt a real share of the window. The
    /// coding default (16,800 with no cap configured) leaves about 46% of the
    /// shipped 32k ceiling; a cap that consumed the window would be a defect,
    /// not a preference.
    #[test]
    fn the_shipped_agent_defaults_leave_room_for_the_reply() {
        let agent = AgentSection::default();
        assert!(
            agent.parallel_tool_calls,
            "a batch the prompt asks for must run concurrently"
        );
        let reserve = agent
            .max_tokens
            .unwrap_or(crate::settings::CODING_MAX_TOKENS) as usize;
        // The send-side ceiling is `budget - reserve - headroom`, the same
        // arithmetic state.rs::compaction_retain applies; it must keep at least
        // two fifths of the window for the prompt.
        let prompt_room = agent.context_budget.saturating_sub(reserve + 1_024);
        assert!(
            prompt_room * 5 >= agent.context_budget * 2,
            "the prompt keeps at least two fifths of the window: {prompt_room} of {} tokens",
            agent.context_budget
        );
    }

    /// The shipped LLM wait is generous, and a file that never named one
    /// inherits it.
    ///
    /// The framework's 60s default was a dead-model guard that a slow reasoning
    /// model or a buffering gateway exceeds while it is working, and the cut
    /// surfaced as `LLM error: Request timed out`. The wait is a workspace
    /// fact now, so an older file has to get the generous one rather than zero.
    #[test]
    fn the_shipped_llm_wait_is_generous_and_inherited() {
        let shipped = AgentSection::default();
        assert_eq!(
            shipped.llm_timeout_secs, 3600,
            "a slow provider is waited out, not cut off"
        );
        assert_eq!(
            shipped.llm_max_retries, 3,
            "a transient failure is retried, not fatal"
        );
        let older = WorkspaceSettings::from_toml(WORKED).expect("an older file parses");
        assert_eq!(
            older.agent.llm_timeout_secs, shipped.llm_timeout_secs,
            "a file that never named the wait inherits the shipped one"
        );
        assert_eq!(
            older.agent.llm_max_retries, shipped.llm_max_retries,
            "and so does the retry budget"
        );
    }

    #[test]
    fn an_old_thinking_context_key_still_loads_and_is_not_written_back() {
        let old = WORKED.replace(
            "permission = \"read-only\"",
            "permission = \"read-only\"\nthinking_context = false",
        );
        let parsed = WorkspaceSettings::from_toml(&old).expect("the removed key still loads");
        assert_eq!(parsed.agent.legacy_thinking_context, Some(false));
        let rendered = parsed.to_toml().expect("renders");
        assert!(
            !rendered.contains("thinking_context"),
            "a removed key is not written back: {rendered}"
        );
    }

    #[test]
    fn a_zero_temperature_is_a_value_not_a_sentinel() {
        let settings = WorkspaceSettings::from_toml(WORKED).expect("parses");
        assert_eq!(
            settings.agent.temperature,
            Some(0.0),
            "0.0 now means greedy decoding, which is why the field is an Option"
        );
    }

    #[test]
    fn an_absent_field_inherits_rather_than_defaulting() {
        let settings = WorkspaceSettings::from_toml(WORKED).expect("parses");
        assert_eq!(
            settings.agent.reasoning_effort, None,
            "absent inherits; it is not an empty value"
        );
        assert_eq!(settings.agent.skills_dir, None);
        assert_eq!(settings.agent.memory_path, None);
        assert!(
            settings.agent.mcp_servers.is_empty(),
            "a workspace adds to the global list, it does not replace it"
        );
    }

    /// A step ceiling from an older file parses and is then ignored: the bound
    /// was removed, so reading it back is migration, not behaviour.
    #[test]
    fn an_old_step_ceiling_is_read_but_never_used() {
        let text = "[agent]\nmax_steps = 1000\n";
        let settings = WorkspaceSettings::from_toml(text).expect("an older file still parses");
        assert_eq!(
            settings.agent.max_steps, 1000,
            "the field is read so the file loads"
        );
        assert_eq!(
            AgentSection::default().max_steps,
            0,
            "and a fresh workspace carries no ceiling at all"
        );
    }

    /// The pair an older file wrote is READ - it is the one fact a migration
    /// needs - but nothing ever writes it again.
    #[test]
    fn a_legacy_selection_is_read_but_never_written() {
        let settings = WorkspaceSettings::from_toml(WORKED).expect("parses");
        let reference = settings.general.legacy_pair().expect("the old pair");
        assert_eq!(reference.provider, "nvidia");
        assert_eq!(reference.model, "glm-5.3-flash");
        assert_eq!(
            settings.general.legacy_active_session, "chat-1",
            "the session it remembered is read too"
        );

        let text = settings.to_toml().expect("renders");
        assert!(
            !text.contains("provider ="),
            "a workspace no longer names a provider: {text}"
        );
        assert!(
            !text.contains("model ="),
            "a workspace no longer names a model: {text}"
        );
        assert!(
            !text.contains("active_session ="),
            "a workspace no longer names the session on screen: {text}"
        );
    }

    /// A half-made legacy pair could not resolve, so it is not migrated.
    #[test]
    fn a_half_made_legacy_selection_is_not_a_choice() {
        let text = "[general]\nprovider = \"nvidia\"\n";
        let settings = WorkspaceSettings::from_toml(text).expect("an old file still parses");
        assert_eq!(settings.general.legacy_pair(), None);
    }

    /// The complete-persona flag is opt-in: absent is the slot composition,
    /// and only an explicit `complete = true` makes the prompt the whole prompt.
    #[test]
    fn the_complete_persona_flag_is_an_opt_in() {
        let fresh = WorkspaceSettings::from_toml("").expect("a fresh workspace parses");
        assert!(!fresh.agent.complete, "the slot composition is the default");
        let declared =
            WorkspaceSettings::from_toml("[agent]\ncomplete = true\n").expect("the flag parses");
        assert!(declared.agent.complete);
        let text = declared.to_toml().expect("renders");
        assert!(
            WorkspaceSettings::from_toml(&text)
                .expect("round-trips")
                .agent
                .complete,
            "the flag survives a save/load round trip"
        );
    }

    #[test]
    fn no_selection_at_all_is_legal() {
        let settings = WorkspaceSettings::from_toml("").expect("a fresh workspace parses");
        assert_eq!(settings.general.legacy_pair(), None);
        assert_eq!(
            settings.agent.permission, "workspace-write",
            "the confinement default survives an empty file"
        );
    }

    /// The written document no longer carries the pair, so what comes back is
    /// the file WITHOUT the legacy input: a second save is the same document.
    #[test]
    fn the_workspace_file_round_trips_without_the_legacy_pair() {
        let mut settings = WorkspaceSettings::from_toml(WORKED).expect("parses");
        settings.general.legacy_provider.clear();
        settings.general.legacy_model.clear();
        settings.general.legacy_active_session.clear();
        let text = settings.to_toml().expect("renders");
        assert_eq!(
            WorkspaceSettings::from_toml(&text).expect("re-parses"),
            settings
        );
    }

    /// A scratch directory no other test shares.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/bsh-settings-tests")
            .join(format!("{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    #[test]
    fn the_workspace_path_sits_under_the_workspace_it_configures() {
        assert_eq!(
            WorkspaceSettings::path(std::path::Path::new("/tmp/proj")),
            std::path::PathBuf::from("/tmp/proj/.bsh/settings/settings.toml"),
            "per workspace by construction, so the file travels with the checkout"
        );
    }

    #[test]
    fn an_absent_workspace_file_is_a_fresh_workspace() {
        let path = scratch("absent").join("settings.toml");
        let loaded = WorkspaceSettings::load(&path).expect("absence is not an error");
        assert_eq!(loaded, WorkspaceSettings::default());
        assert!(
            loaded.general.legacy_provider.is_empty(),
            "it selects nothing"
        );
        assert!(!path.exists(), "reading must not create the file it read");
    }

    #[test]
    fn the_workspace_file_round_trips_through_the_disk() {
        let original = WorkspaceSettings::from_toml(WORKED).expect("the fixture parses");
        let path = WorkspaceSettings::path(&scratch("ws-root"));
        original.save(&path).expect("saves, creating the directory");
        assert!(path.exists(), "save must create its directory");
        let reloaded = WorkspaceSettings::load(&path).expect("loads");
        assert_eq!(
            reloaded.agent, original.agent,
            "a save/load round trip must not lose an agent field"
        );
        assert_eq!(
            reloaded.general.legacy_pair(),
            None,
            "the legacy pair is not written, so it does not come back"
        );
        assert_eq!(
            reloaded.general.legacy_active_session, "",
            "and neither does the retired session id"
        );
    }

    /// A workspace's own servers get the same treatment as the global list:
    /// the environment is written inside the block that owns it, so appending a
    /// server cannot move a proxy onto it.
    #[test]
    fn the_saved_workspace_file_binds_each_environment_to_its_own_server() {
        let positional = r#"
[agent]

[[agent.mcp_servers]]
name = "exa"
command = "npx"

[agent.mcp_servers.env]
USE_PROXY = "true"

[[agent.mcp_servers]]
name = "zgrep"
command = "zg"
"#;
        let settings =
            WorkspaceSettings::from_toml(positional).expect("the positional shape still reads");
        assert_eq!(settings.agent.mcp_servers.len(), 2);
        let text = settings.to_toml().expect("renders");
        assert!(
            !text.contains("[agent.mcp_servers.env]"),
            "a server's environment is not a section below the list:\n{text}"
        );
        assert!(
            text.contains("env = {"),
            "it lives in its own block:\n{text}"
        );
        let reparsed = WorkspaceSettings::from_toml(&text).expect("re-parses");
        assert_eq!(reparsed.agent.mcp_servers, settings.agent.mcp_servers);
    }

    #[test]
    fn the_rendered_workspace_toml_reparses_to_the_same_value() {
        let original = WorkspaceSettings::from_toml(WORKED).expect("the fixture parses");
        let text = original.to_toml().expect("renders");
        let reparsed =
            WorkspaceSettings::from_toml(&text).expect("its own output must be valid input");
        assert_eq!(reparsed.agent, original.agent);
        assert_eq!(reparsed.disabled, original.disabled);
        assert_eq!(reparsed.general.legacy_pair(), None);
    }

    /// Issue #466: the generation-policy switch is a setting like any other.
    ///
    /// A file written before the field existed installs it as `off`, so an
    /// upgrade never starts shaping requests; once the reader names a mode it
    /// survives the save/load round trip; and every spelling the resolver
    /// accepts means the mode it names.
    #[test]
    fn the_generation_policy_setting_round_trips_and_defaults_to_off() {
        let older = WorkspaceSettings::from_toml("[agent]\ntemperature = 0.2\n")
            .expect("a file without the field still parses");
        assert_eq!(older.agent.generation_policy, "off");
        assert_eq!(
            generation_policy_mode(&older.agent.generation_policy),
            Some(agent::generation::Mode::Off)
        );

        let mut settings = older;
        settings.agent.generation_policy = "adaptive".to_string();
        let text = settings.to_toml().expect("renders");
        assert!(
            text.contains("generation_policy = \"adaptive\""),
            "the switch is written:\n{text}"
        );
        let reparsed = WorkspaceSettings::from_toml(&text).expect("re-parses");
        assert_eq!(reparsed.agent.generation_policy, "adaptive");

        // The accepted spellings, and the refusal that keeps a typo from
        // enabling a mode: `None` is what a build reports and treats as off.
        for (value, expected) in [
            ("", agent::generation::Mode::Off),
            ("off", agent::generation::Mode::Off),
            ("disabled", agent::generation::Mode::Off),
            ("false", agent::generation::Mode::Off),
            ("observe", agent::generation::Mode::Observe),
            ("OBserve", agent::generation::Mode::Observe),
            ("adaptive", agent::generation::Mode::Adaptive),
            ("on", agent::generation::Mode::Adaptive),
            ("enabled", agent::generation::Mode::Adaptive),
        ] {
            assert_eq!(generation_policy_mode(value), Some(expected), "{value}");
        }
        for value in ["adaptve", "always", "obs"] {
            assert_eq!(generation_policy_mode(value), None, "{value} is not a mode");
        }
    }
}
