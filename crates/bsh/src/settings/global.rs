//! The global settings file: everything that crosses workspaces.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One automation task: an instruction that runs in a session on a cadence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Schedule {
    /// Stable identifier, unique within the settings file.
    pub(crate) id: String,
    /// Task name, bounded by [`GlobalSettings::NAME_LIMIT`].
    pub(crate) name: String,
    /// The instruction the task sends to its session.
    pub(crate) prompt: String,
    /// The session the task runs in.
    #[serde(default)]
    pub(crate) session_id: String,
    /// Seconds between runs; zero means the task runs once.
    #[serde(default)]
    pub(crate) every_seconds: u64,
    /// Whether the task still triggers.
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
    /// Unix seconds of the last run; zero when it has never run.
    #[serde(default)]
    pub(crate) last_run: u64,
}

/// A boolean that is on when unset, for task fields that default to enabled.
fn default_true() -> bool {
    true
}

/// Why a task could not be created, under the reference own refusals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScheduleRefusal {
    /// The name is empty or longer than [`GlobalSettings::NAME_LIMIT`].
    Name,
    /// The instruction is empty.
    Prompt,
    /// The id is empty, or a task already carries it.
    Id,
    /// No task carries the id.
    Unknown,
}

impl GlobalSettings {
    /// The longest task name the reference accepts.
    pub(crate) const NAME_LIMIT: usize = 120;

    /// Append an automation task, answering with its id.
    pub(crate) fn add_schedule(
        &mut self,
        name: &str,
        prompt: &str,
        session_id: &str,
        every_seconds: u64,
    ) -> Result<String, ScheduleRefusal> {
        let now = unix_now();
        let mut id = format!("task-{now}");
        // Two tasks created in the same second must not share an id: one would
        // shadow the other in every lookup the pane and the clock do.
        let mut suffix = 1;
        while self.schedules.iter().any(|entry| entry.id == id) {
            id = format!("task-{now}-{suffix}");
            suffix += 1;
        }
        self.add_schedule_with_id(&id, name, prompt, session_id, every_seconds)?;
        Ok(id)
    }

    /// Append a task under an id the caller minted.
    pub(crate) fn add_schedule_with_id(
        &mut self,
        id: &str,
        name: &str,
        prompt: &str,
        session_id: &str,
        every_seconds: u64,
    ) -> Result<(), ScheduleRefusal> {
        let id = id.trim();
        let name = name.trim();
        let prompt = prompt.trim();
        if id.is_empty() || self.schedules.iter().any(|entry| entry.id == id) {
            return Err(ScheduleRefusal::Id);
        }
        if name.is_empty() || name.chars().count() > Self::NAME_LIMIT {
            return Err(ScheduleRefusal::Name);
        }
        if prompt.is_empty() {
            return Err(ScheduleRefusal::Prompt);
        }
        self.schedules.push(Schedule {
            id: id.to_string(),
            name: name.to_string(),
            prompt: prompt.to_string(),
            session_id: session_id.to_string(),
            every_seconds,
            enabled: true,
            last_run: 0,
        });
        Ok(())
    }

    /// Change fields on one task; `None` leaves that field alone.
    pub(crate) fn edit_schedule(
        &mut self,
        id: &str,
        name: Option<&str>,
        prompt: Option<&str>,
        every_seconds: Option<u64>,
        enabled: Option<bool>,
    ) -> Result<(), ScheduleRefusal> {
        if let Some(name) = name {
            let name = name.trim();
            if name.is_empty() || name.chars().count() > Self::NAME_LIMIT {
                return Err(ScheduleRefusal::Name);
            }
        }
        if let Some(prompt) = prompt
            && prompt.trim().is_empty()
        {
            return Err(ScheduleRefusal::Prompt);
        }
        let Some(entry) = self.schedules.iter_mut().find(|entry| entry.id == id) else {
            return Err(ScheduleRefusal::Unknown);
        };
        if let Some(name) = name {
            entry.name = name.trim().to_string();
        }
        if let Some(prompt) = prompt {
            entry.prompt = prompt.trim().to_string();
        }
        if let Some(every_seconds) = every_seconds {
            entry.every_seconds = every_seconds;
        }
        if let Some(enabled) = enabled {
            entry.enabled = enabled;
        }
        Ok(())
    }

    /// Apply one queued request from the model's schedule tools.
    pub(crate) fn apply_schedule_request(
        &mut self,
        request: &crate::schedule::ScheduleRequest,
    ) -> Result<(), ScheduleRefusal> {
        use crate::schedule::ScheduleRequest;
        match request {
            ScheduleRequest::Create {
                id,
                name,
                prompt,
                session_id,
                every_seconds,
            } => self.add_schedule_with_id(id, name, prompt, session_id, *every_seconds),
            ScheduleRequest::Edit {
                id,
                name,
                prompt,
                every_seconds,
                enabled,
            } => self.edit_schedule(
                id,
                name.as_deref(),
                prompt.as_deref(),
                *every_seconds,
                *enabled,
            ),
            ScheduleRequest::Remove { id } => {
                if self.remove_schedule(id) {
                    Ok(())
                } else {
                    Err(ScheduleRefusal::Unknown)
                }
            }
        }
    }

    /// Drop a task; false when no task carries the id.
    pub(crate) fn remove_schedule(&mut self, id: &str) -> bool {
        let before = self.schedules.len();
        self.schedules.retain(|entry| entry.id != id);
        before != self.schedules.len()
    }

    /// Flip a task between enabled and inactive; false when the id is unknown.
    pub(crate) fn toggle_schedule(&mut self, id: &str) -> bool {
        let Some(entry) = self.schedules.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        entry.enabled = !entry.enabled;
        true
    }

    /// Whether a task triggers at `now`.
    pub(crate) fn is_due(&self, schedule: &Schedule, now: u64) -> bool {
        if !schedule.enabled {
            return false;
        }
        if schedule.last_run == 0 {
            return true;
        }
        schedule.every_seconds != 0
            && now.saturating_sub(schedule.last_run) >= schedule.every_seconds
    }

    /// The tasks due at `now`, in file order.
    pub(crate) fn due_schedules(&self, now: u64) -> Vec<String> {
        self.schedules
            .iter()
            .filter(|entry| self.is_due(entry, now))
            .map(|entry| entry.id.clone())
            .collect()
    }

    /// When a task runs next: `now` while it is due, `None` when it is off or
    /// its single run has already happened.
    pub(crate) fn next_run(&self, schedule: &Schedule, now: u64) -> Option<u64> {
        if !schedule.enabled {
            return None;
        }
        if schedule.last_run == 0 {
            return Some(now);
        }
        if schedule.every_seconds == 0 {
            return None;
        }
        Some(schedule.last_run + schedule.every_seconds)
    }

    /// Record that a task ran at `now`. A one-shot task turns itself off, so a
    /// restart does not run it a second time.
    pub(crate) fn mark_schedule_ran(&mut self, id: &str, now: u64) {
        if let Some(entry) = self.schedules.iter_mut().find(|entry| entry.id == id) {
            entry.last_run = now;
            if entry.every_seconds == 0 {
                entry.enabled = false;
            }
        }
    }
}

/// Unix seconds, or zero if the clock is before the epoch.
pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Why a settings file was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SettingsError {
    /// The file could not be read.
    Io(String),
    /// The file did not parse.
    Parse(String),
    /// A model leaf carried no model id.
    EmptyModel(String),
    /// A provider carried no base URL.
    EmptyBaseUrl(String),
    /// An extension entry carried no id.
    EmptyExtention,
    /// Two extension entries carried the same id.
    DuplicateExtention(String),
    /// A preset carries a level or a path scope that cannot be honoured.
    InvalidPreset {
        /// The preset id.
        preset: String,
        /// What is wrong, with the field named.
        why: String,
    },
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(why) => write!(f, "cannot read the settings file: {why}"),
            Self::Parse(why) => write!(f, "cannot parse the settings file: {why}"),
            Self::EmptyModel(id) => write!(f, "the model {id:?} carries no model id"),
            Self::EmptyBaseUrl(id) => write!(f, "the provider {id:?} carries no base URL"),
            Self::EmptyExtention => write!(f, "an extension entry carries no id"),
            Self::DuplicateExtention(id) => {
                write!(f, "the extension {id:?} is installed twice")
            }
            Self::InvalidPreset { preset, why } => {
                write!(f, "the preset {preset:?} is invalid: {why}")
            }
        }
    }
}

impl std::error::Error for SettingsError {}

/// One directory skills are discovered in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct SkillSource {
    /// The display name, e.g. `Bos` or `DSH`.
    pub(crate) name: String,
    /// The directory, as the reader typed it.
    pub(crate) path: String,
    /// Whether this source contributes skills. A switched-off source is kept in
    /// the list, with its path, so switching it back on needs no retyping.
    pub(crate) enabled: bool,
}

impl Default for SkillSource {
    fn default() -> Self {
        Self {
            name: String::new(),
            path: String::new(),
            enabled: true,
        }
    }
}

/// A reference to one model in the provider tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ModelRef {
    /// The provider id, as it appears in the tree.
    pub(crate) provider: String,
    /// The model's nickname under that provider.
    pub(crate) model: String,
}

/// The local web-search tool's endpoint, budget and request shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct WebSearchSection {
    /// The Search API base, without the operation path.
    pub(crate) base_url: String,
    /// Results one search asks for; the tool clamps it to 1..=50.
    pub(crate) results_per_search: usize,
    /// Request method: "post" (JSON body) or "get" (query string).
    pub(crate) method: String,
    /// The operation appended to the base URL.
    pub(crate) path: String,
    /// The request field carrying the query.
    pub(crate) query_key: String,
    /// The request field carrying the result budget; empty omits it.
    pub(crate) count_key: String,
    /// Static extra fields merged into every request (e.g. `search_depth`).
    pub(crate) body: BTreeMap<String, serde_json::Value>,
    /// The response array holding the hits.
    pub(crate) results_key: String,
    /// The hit field carrying the URL.
    pub(crate) url_key: String,
    /// The hit field carrying a title; empty omits titles.
    pub(crate) title_key: String,
    /// The hit field carrying a snippet; empty omits snippets.
    pub(crate) snippet_key: String,
    /// The hit field carrying a publication date; empty omits dates.
    pub(crate) date_key: String,
}

impl Default for WebSearchSection {
    fn default() -> Self {
        Self {
            base_url: crate::web::DEFAULT_BASE_URL.to_string(),
            results_per_search: crate::web::DEFAULT_RESULTS,
            method: "post".to_string(),
            path: "search".to_string(),
            query_key: "query".to_string(),
            count_key: "count".to_string(),
            body: BTreeMap::from([("need_content".to_string(), serde_json::Value::Bool(false))]),
            results_key: "results".to_string(),
            url_key: "url".to_string(),
            title_key: "title".to_string(),
            snippet_key: "snippet".to_string(),
            date_key: "date".to_string(),
        }
    }
}

/// Decision Intelligence settings (issue #538). The provider is optional and
/// disabled by default: with `enabled = false` the original LLM path is used
/// and no provider is constructed, validated or called.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionSection {
    /// Whether Decision Intelligence is enabled.
    pub(crate) enabled: bool,
    /// "shadow" (record recommendations only) or "flagged" (allow contract-gated
    /// automatic adoption at call sites).
    pub(crate) mode: String,
    /// Registered provider adapter kind: "http", "jev", "deterministic", "mock"
    /// or a host-registered custom kind.
    pub(crate) provider_kind: String,
    /// Optional provider id recorded in the decision journal.
    pub(crate) provider_id: String,
    /// Provider endpoint URL (http/https). Used as `url` for `http` and as
    /// `endpoint` for `jev`.
    pub(crate) url: String,
    /// Vault entry holding the provider API key; the credential itself is never
    /// written to settings.toml.
    pub(crate) api_key_vault: String,
    /// Legacy inline credential accepted on read for one release; never written
    /// back by the settings writer. Prefer the vault or `api_key_env`.
    #[serde(rename = "api_key", default, skip_serializing)]
    pub(crate) legacy_api_key: Option<String>,
    /// Environment variable holding the provider API key (used when no vault
    /// entry or legacy inline key is configured).
    pub(crate) api_key_env: String,
    /// Provider model id.
    pub(crate) model_id: String,
    /// Provider model version.
    pub(crate) model_version: String,
    /// Per-call provider timeout in milliseconds.
    pub(crate) timeout_ms: u64,
    /// Preferred candidate order for the deterministic local rules provider.
    pub(crate) preference: Vec<String>,
    /// Contracts allowed to trigger; empty allows every registered contract.
    pub(crate) enabled_contracts: Vec<String>,
    /// Journal constraints.
    #[serde(default)]
    pub(crate) journal: DecisionJournalSection,
    /// Provider router constraints.
    #[serde(default)]
    pub(crate) router: DecisionRouterSection,
    /// Extra adapter-specific provider options passed through unchanged.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) options: BTreeMap<String, serde_json::Value>,
}

impl Default for DecisionSection {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "shadow".to_string(),
            provider_kind: "http".to_string(),
            provider_id: String::new(),
            url: String::new(),
            api_key_vault: "decision:api_key".to_string(),
            legacy_api_key: None,
            api_key_env: String::new(),
            model_id: String::new(),
            model_version: String::new(),
            timeout_ms: 5_000,
            preference: Vec::new(),
            enabled_contracts: Vec::new(),
            journal: DecisionJournalSection::default(),
            router: DecisionRouterSection::default(),
            options: BTreeMap::new(),
        }
    }
}

impl DecisionSection {
    /// The vault entry name the API key is stored under.
    pub(crate) fn vault_entry(&self) -> &str {
        let trimmed = self.api_key_vault.trim();
        if trimmed.is_empty() {
            "decision:api_key"
        } else {
            trimmed
        }
    }
}

/// Decision journal constraints in the BSH settings file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionJournalSection {
    /// Maximum retained records.
    pub(crate) capacity: usize,
    /// Retention window in milliseconds.
    pub(crate) max_age_ms: u64,
    /// Whether redacted input content is recorded; false stores a digest only.
    pub(crate) include_inputs: bool,
    /// Maximum characters kept per string value.
    pub(crate) max_string_chars: usize,
}

impl Default for DecisionJournalSection {
    fn default() -> Self {
        Self {
            capacity: 512,
            max_age_ms: 7 * 24 * 60 * 60 * 1_000,
            include_inputs: false,
            max_string_chars: 256,
        }
    }
}

/// Decision provider router constraints in the BSH settings file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionRouterSection {
    /// Deadline applied when a request carries none.
    pub(crate) default_deadline_ms: u64,
    /// Maximum provider attempts; zero means one per eligible provider.
    pub(crate) max_attempts: usize,
}

impl Default for DecisionRouterSection {
    fn default() -> Self {
        Self {
            default_deadline_ms: 10_000,
            max_attempts: 1,
        }
    }
}

/// The global settings file, as `~/.bos/bsh/settings.toml` holds them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct GlobalSettings {
    /// Format version; each file versions independently.
    pub(crate) schema_version: u32,
    /// Machine preferences: the app's appearance and behaviour.
    pub(crate) general: General,
    /// The skill folder every workspace inherits unless it sets its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) skills_dir: Option<String>,
    /// Every directory skills are discovered in, in precedence order.
    pub(crate) skill_sources: Vec<SkillSource>,
    /// MCP servers every workspace gets, merged with each workspace's own.
    pub(crate) mcp_servers: Vec<serde_json::Value>,
    /// The federation node this app runs, when it runs one.
    #[serde(default)]
    pub(crate) federation: FederationSection,
    /// The provider tree, keyed by a concrete provider id.
    pub(crate) providers: BTreeMap<String, Provider>,
    /// Model providers contributed by installed extension packages, keyed by
    /// provider id.
    #[serde(skip)]
    pub(crate) plugin_providers: BTreeMap<String, Provider>,
    /// Agent presets contributed by installed extension packages.
    #[serde(skip)]
    pub(crate) plugin_presets: BTreeMap<String, Preset>,
    /// Whether a contributed provider needs a credential.
    #[serde(skip)]
    pub(crate) plugin_provider_keys: BTreeMap<String, bool>,
    /// The extension ids that contributed each plugin provider.
    #[serde(skip)]
    pub(crate) plugin_provider_owners: BTreeMap<String, String>,
    /// Agent preset declarations, keyed by preset id. A declaration with the
    /// same id as a shipped preset replaces it outright.
    pub(crate) presets: BTreeMap<String, Preset>,
    /// The installed extension inventory. Order is the reader's, and the ids
    /// are checked for repetition because an array of tables does not make
    /// them unique the way a map key would.
    #[serde(default, alias = "extentions")]
    pub(crate) extensions: Vec<InstalledExtension>,
    /// Git URL of the extension market. Empty means the official provider.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) extension_market_url: String,
    /// Remote plugin-market index URLs, in display order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) market_indexes: Vec<String>,
    /// The automation tasks: a machine-level instruction and the session it
    /// runs in, on a cadence. A task names a session rather than belonging to
    /// one workspace, so the list is global.
    #[serde(default)]
    pub(crate) schedules: Vec<super::Schedule>,
    /// The workspace registry.
    pub(crate) workspaces: Vec<WorkspaceRef>,
    /// The local web-search tool's endpoint and per-search budget.
    #[serde(default)]
    pub(crate) web_search: WebSearchSection,
    /// Optional Decision Intelligence provider and policy settings.
    #[serde(default)]
    pub(crate) decision: DecisionSection,
    /// The model a session uses when it names none of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_model: Option<ModelRef>,
    /// The preset a session takes when it names none. The reference keeps this
    /// as the registry's selectedDefault, resolved over the deployment default.
    #[serde(default = "default_preset")]
    pub(crate) default_preset: String,
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            schema_version: 0,
            general: General::default(),
            skills_dir: None,
            skill_sources: Vec::new(),
            schedules: Vec::new(),
            mcp_servers: Vec::new(),
            providers: BTreeMap::new(),
            plugin_providers: BTreeMap::new(),
            plugin_presets: BTreeMap::new(),
            plugin_provider_keys: BTreeMap::new(),
            plugin_provider_owners: BTreeMap::new(),
            presets: BTreeMap::new(),
            extensions: Vec::new(),
            extension_market_url: String::new(),
            market_indexes: Vec::new(),
            workspaces: Vec::new(),
            web_search: WebSearchSection::default(),
            decision: DecisionSection::default(),
            federation: FederationSection::default(),
            default_model: None,
            default_preset: default_preset(),
        }
    }
}

/// How strictly federation transport is validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SecurityProfile {
    /// Local development: plaintext is allowed and the settings are advisory.
    #[default]
    Development,
    /// Production: an insecure transport refuses to start.
    Production,
}
/// The federation node's persisted settings.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FederationSection {
    /// Whether this app runs a federation node.
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
    /// The node profile this machine runs by default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) profile: String,
    /// Offer trusted peers' capabilities to the model as tools.
    #[serde(default)]
    pub(crate) include_remote_tools: bool,
    /// Identity seed file; empty uses the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) identity_path: Option<String>,
    /// Peer and grant file; empty uses the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) peers_path: Option<String>,
    /// Zenoh endpoints to connect to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) endpoints: Vec<String>,
    /// Zenoh endpoints to listen on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) listen: Vec<String>,
    /// Zenoh mode; empty means peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mode: Option<String>,
    /// CA bundle that verifies federation peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tls_ca: Option<String>,
    /// Certificate this node presents to peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tls_cert: Option<String>,
    /// Private key for the certificate above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tls_key: Option<String>,
    /// Require peers to present a client certificate.
    #[serde(default)]
    pub(crate) tls_mtls: bool,
    /// Check the peer certificate's name against the endpoint (default true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tls_verify_name: Option<bool>,
    /// The federation this node advertises membership in, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) federation_id: Option<String>,
    /// Install a local knowledge service for peers with a knowledge grant.
    #[serde(default)]
    pub(crate) knowledge_enabled: bool,
    /// The name this node shows to peers; empty uses the machine's host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) node_name: Option<String>,
    /// Read-only capability ids this node exposes to granted peers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) expose: Vec<String>,
    /// The directory the exposed file tools are confined to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expose_root: Option<String>,
    /// Accept remote work: peer-owned tasks and objective delegations.
    #[serde(default = "default_true")]
    pub(crate) remote_work: bool,
    /// The most steps one remote run may use.
    #[serde(default = "default_remote_steps")]
    pub(crate) max_task_steps: u32,
    /// The most tokens one remote run may use.
    #[serde(default = "default_remote_tokens")]
    pub(crate) max_task_tokens: u64,
    /// The longest wall clock one remote run may claim.
    #[serde(default = "default_remote_deadline_ms")]
    pub(crate) max_task_deadline_ms: u64,
    /// The deployment profile. Production refuses an insecure transport.
    #[serde(default)]
    pub(crate) security: SecurityProfile,
    /// Where the node identity lives: "file" (default) or "keychain".
    #[serde(default = "default_identity_custody")]
    pub(crate) identity_custody: String,
}

/// The shipped identity custody backend.
fn default_identity_custody() -> String {
    "file".to_string()
}

/// The shipped remote-work step cap.
fn default_remote_steps() -> u32 {
    20
}

/// The shipped remote-work token cap.
fn default_remote_tokens() -> u64 {
    200_000
}

/// The shipped remote-work deadline cap, in milliseconds.
fn default_remote_deadline_ms() -> u64 {
    600_000
}

impl FederationSection {
    /// Refuse a production configuration whose transport is not authenticated
    /// and encrypted.
    pub(crate) fn validate_transport(&self) -> Result<(), String> {
        if !matches!(self.security, SecurityProfile::Production) {
            return Ok(());
        }
        let tls = self.tls_ca.is_some() && self.tls_cert.is_some() && self.tls_key.is_some();
        if !tls {
            return Err(
                "production federation requires TLS material (tls_ca, tls_cert, tls_key)"
                    .to_string(),
            );
        }
        if self.tls_verify_name == Some(false) {
            return Err("production federation must verify the peer certificate name".to_string());
        }
        if !self.tls_mtls {
            return Err("production federation requires mutual TLS (tls_mtls = true)".to_string());
        }
        for endpoint in self.endpoints.iter().chain(self.listen.iter()) {
            if !endpoint.starts_with("tls/") {
                return Err(format!(
                    "production federation refuses the non-TLS endpoint {endpoint}"
                ));
            }
        }
        Ok(())
    }

    /// Whether this node accepts remote work at all.
    pub(crate) fn remote_work_enabled(&self) -> bool {
        self.enabled && self.remote_work
    }

    /// Refuse a peer task that asks for more than this node's policy permits.
    pub(crate) fn admits_task(
        &self,
        steps: u32,
        tokens: u64,
        deadline_ms: u64,
    ) -> Result<(), &'static str> {
        if !self.remote_work_enabled() {
            return Err("remote work is disabled on this node");
        }
        if steps > self.max_task_steps
            || tokens > self.max_task_tokens
            || deadline_ms > self.max_task_deadline_ms
        {
            return Err("the request asks for more than this node's remote-work budget");
        }
        Ok(())
    }

    /// Refuse a delegation when remote work is off.
    pub(crate) fn admits_delegation(&self) -> Result<(), &'static str> {
        if !self.remote_work_enabled() {
            return Err("remote work is disabled on this node");
        }
        Ok(())
    }

    /// The budget a peer request may actually use: its ask, capped.
    pub(crate) fn clamp_task_budget(
        &self,
        steps: u32,
        tokens: u64,
        deadline_ms: u64,
    ) -> (u32, u64, u64) {
        (
            steps.min(self.max_task_steps),
            tokens.min(self.max_task_tokens),
            deadline_ms.min(self.max_task_deadline_ms),
        )
    }
}

impl Default for FederationSection {
    fn default() -> Self {
        Self {
            enabled: true,
            profile: String::new(),
            include_remote_tools: false,
            identity_path: None,
            peers_path: None,
            endpoints: Vec::new(),
            listen: Vec::new(),
            mode: None,
            tls_ca: None,
            tls_cert: None,
            tls_key: None,
            tls_mtls: false,
            tls_verify_name: None,
            federation_id: None,
            knowledge_enabled: false,
            node_name: None,
            expose: Vec::new(),
            expose_root: None,
            remote_work: true,
            max_task_steps: default_remote_steps(),
            max_task_tokens: default_remote_tokens(),
            max_task_deadline_ms: default_remote_deadline_ms(),
            security: SecurityProfile::Development,
            identity_custody: default_identity_custody(),
        }
    }
}

/// The preset a fresh install selects.
fn default_preset() -> String {
    "standard".to_string()
}

/// The executor directories a fresh install looks in, in precedence order.
pub(crate) const EXECUTOR_DIRS: &[(&str, &str)] = &[
    ("Bos", "~/.bos/skills"),
    ("DSH", "~/.dsh/skills"),
    ("Agents", "~/.agents/skills"),
    ("Claude", "~/.claude/skills"),
    ("Codebuddy", "~/.codebuddy/skills"),
    ("Codex", "~/.codex/skills"),
];

/// The display name of the executor that owns a directory, or the directory's
/// own last segment when it is not one of the known executors.
pub(crate) fn source_name_for(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    if let Some((name, _)) = EXECUTOR_DIRS.iter().find(|(_, p)| *p == trimmed) {
        return (*name).to_string();
    }
    trimmed
        .rsplit('/')
        .next()
        .filter(|leaf| !leaf.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

/// The executor directories that exist on this machine, in rank order.
pub(crate) fn default_skill_sources() -> Vec<SkillSource> {
    EXECUTOR_DIRS
        .iter()
        .filter(|(_, path)| source_exists(path))
        .map(|(name, path)| SkillSource {
            name: (*name).to_string(),
            path: (*path).to_string(),
            enabled: true,
        })
        .collect()
}

/// Whether a stored directory path exists, expanding a leading tilde.
fn source_exists(path: &str) -> bool {
    let expanded = PathBuf::from(shellexpand::tilde(path).into_owned());
    expanded.is_dir() || path.trim().trim_end_matches('/') == "~/.bos/skills"
}

/// Machine preferences and window state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct General {
    /// The palette mode: "light", "dark" or "system".
    pub(crate) theme_mode: String,
    /// An extension theme id to apply over the kit palette, when selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) extension_theme: Option<String>,
    /// The interface language.
    pub(crate) lang: String,
    /// The conversation content size in px.
    pub(crate) content_font_size: u32,
    /// The sidebar list's font size in px; `None` keeps the shipped size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sidebar_font_size: Option<u32>,
    /// The interface font family; empty keeps the platform default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) ui_font_family: String,
    /// The code font family; empty keeps the platform monospace default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) code_font_family: String,
    /// The content width a reader dragged out, or none while the column
    /// follows the reference's own clamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) content_width: Option<f32>,
    /// The sidebar width a reader dragged out, or none while the column takes
    /// the reference's own default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sidebar_width: Option<f32>,
    /// How much of a turn the conversation renders.
    pub(crate) transcript_view: String,
    /// Whether the Trajectory timeline draws each block at its actual duration.

    /// The reference keeps this in localStorage (`dsh.trajectory.duration`),
    /// so it is a preference about the reader rather than about a workspace;
    /// bsh stores it in the settings tree, which is where its other view
    /// preferences live.
    pub(crate) traj_actual_duration: bool,
    /// Whether the Trajectory timeline places blocks by real timestamp.
    pub(crate) traj_actual_time: bool,
    /// Where a link in a message opens.
    pub(crate) link_opening: String,
    /// What Enter does while a turn streams.
    pub(crate) composer_enter: String,
    /// How much performance and usage detail to show.
    pub(crate) performance_usage: String,
    /// Show the coding view: the trajectory tab and the Agent preset switch.
    pub(crate) developer_tools: bool,
    /// Register the turn's tools through the capability model.
    #[serde(default)]
    pub(crate) capability_registry: bool,
    /// Whether presets apply at all: the master switch over the whole system.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) presets_enabled: Option<bool>,
    /// Whether heel is applied at all: the master switch over the SANDBOX.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sandbox_enabled: Option<bool>,
    /// How the Diff pane presents a comparison: "unified" or "split".
    pub(crate) diff_mode: String,
    /// Whether the Diff pane wraps long lines.
    pub(crate) diff_wrap: bool,
    /// The session-list ordering a reader chose.
    pub(crate) session_sort: String,
    /// The application the workspace was last opened in, by catalog id.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) open_in_app: String,
    /// Whether the Workspace Launcher opens on the Start surface at launch.
    #[serde(default = "default_true")]
    pub(crate) launcher_on_start: bool,
    /// The workspace that was open; empty while none is registered.
    pub(crate) active_workspace: String,
    /// The session last on screen; empty while none has been selected.
    pub(crate) active_session: String,
}

impl Default for General {
    fn default() -> Self {
        Self {
            theme_mode: "system".to_string(),
            extension_theme: None,
            lang: "en".to_string(),
            content_font_size: 16,
            sidebar_font_size: None,
            ui_font_family: String::new(),
            code_font_family: String::new(),
            content_width: None,
            sidebar_width: None,
            transcript_view: super::DEFAULT_TRANSCRIPT_VIEW.to_string(),
            traj_actual_duration: false,
            // The clock is on by default: the equal-width reading still places
            // every block at the instant it happened.
            traj_actual_time: true,
            link_opening: "sidebar".to_string(),
            composer_enter: "queue".to_string(),
            performance_usage: "detailed".to_string(),
            developer_tools: true,
            capability_registry: false,
            // Absent is enabled: a fresh file and every file written before the
            // master switch existed apply their preset.
            presets_enabled: None,
            // Absent is enabled: a fresh file confines the shell with heel, as
            // every file written before this switch existed does.
            sandbox_enabled: None,
            diff_mode: super::DEFAULT_DIFF_MODE.to_string(),
            diff_wrap: false,
            session_sort: String::new(),
            open_in_app: String::new(),
            launcher_on_start: true,
            active_workspace: String::new(),
            active_session: String::new(),
        }
    }
}

impl General {
    /// Whether presets apply, with the absent value resolving to enabled.
    pub(crate) fn presets_active(&self) -> bool {
        self.presets_enabled.unwrap_or(true)
    }

    /// Whether heel is applied, with the absent value resolving to enabled.
    pub(crate) fn sandbox_active(&self) -> bool {
        self.sandbox_enabled.unwrap_or(true)
    }
}

/// Whether a bool is false, for `skip_serializing_if`.
fn is_false(value: &bool) -> bool {
    !*value
}

/// One provider: one connection, and the models reached through it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Provider {
    /// Display name. Absent shows the provider id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// The API base URL.
    pub(crate) base_url: String,
    /// The vault entry id this provider reads its API key from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) api_key_vault: Option<String>,
    /// A plaintext key from a settings document written before the vault became
    /// the only credential source.
    #[serde(rename = "api_key", default, skip_serializing)]
    pub(crate) legacy_api_key: Option<String>,
    /// Whether the user declared this connection by hand instead of picking
    /// the provider from the shipped catalog. Written only when true.
    #[serde(skip_serializing_if = "is_false")]
    pub(crate) declared: bool,
    /// The wire protocol a new model of this family speaks, written only when
    /// the pane changed it. A shipped family carries its own here, so the
    /// family choice survives without a leaf to hold it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) api_mode: Option<String>,
    /// Whether the endpoint needs a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) requires_key: Option<bool>,
    /// The models this provider offers, keyed by nickname.
    #[serde(flatten)]
    pub(crate) models: BTreeMap<String, ModelEntry>,
}

/// One model under a provider.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelEntry {
    /// The model id the API is called with. Required.
    pub(crate) model: String,
    /// Display name. Absent shows the model id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// Output cap for this model. Absent leaves the workspace's value - and
    /// then the coding default - in charge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_tokens: Option<u32>,
    /// The model's input context window in tokens. Absent uses the workspace
    /// budget, then the window detected from the model id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) context_window: Option<u32>,
    /// The token count at which auto-compaction starts for this model.
    /// Absent derives it from the context window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auto_compact_threshold: Option<u32>,
    /// The wire protocol; absent uses the engine's own default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) api_mode: Option<String>,
    /// Reasoning effort; absent uses the engine's own default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<String>,
    /// Declared input types. Absent means undeclared, which reads as
    /// permissive, so a model written before this field keeps sending images.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) input_types: Option<Vec<String>>,
}

/// The shell sandbox a preset asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum SandboxChoice {
    /// Confine shell commands with heel.
    #[serde(rename = "heel")]
    Heel,
    /// Run shell commands unconfined; requires a full-access ceiling.
    #[serde(rename = "none")]
    Off,
}

impl SandboxChoice {
    /// The value the preset's TOML uses.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Heel => "heel",
            Self::Off => "none",
        }
    }
}

impl<'de> Deserialize<'de> for SandboxChoice {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = SandboxChoice;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("sandbox: \"heel\" or \"none\"")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match value {
                    "heel" => Ok(SandboxChoice::Heel),
                    "none" => Ok(SandboxChoice::Off),
                    other => Err(E::custom(format!(
                        "sandbox: expected \"heel\" or \"none\", got \"{other}\""
                    ))),
                }
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

/// What a policy refusal means for the call that met it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PolicyMode {
    /// A refusal stops the call.
    #[default]
    Required,
    /// A refusal is recorded and reported, and the call proceeds.
    Advisory,
}

impl PolicyMode {
    /// The value the preset's TOML uses.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Advisory => "advisory",
        }
    }
}

/// The highest authorization level a preset may declare.
pub(crate) const MAX_PRESET_LEVEL: u8 = 4;

/// Read a preset's `level`.
fn deserialize_level<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Option<u8>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("level: an integer 0..=4")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            u8::try_from(value)
                .ok()
                .filter(|level| *level <= MAX_PRESET_LEVEL)
                .map(Some)
                .ok_or_else(|| {
                    E::custom(format!(
                        "level: expected an integer 0..={MAX_PRESET_LEVEL}, got {value}"
                    ))
                })
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if (0..=i64::from(MAX_PRESET_LEVEL)).contains(&value) {
                Ok(Some(value as u8))
            } else {
                Err(E::custom(format!(
                    "level: expected an integer 0..={MAX_PRESET_LEVEL}, got {value}"
                )))
            }
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            let level = match value.trim() {
                "inspect" => 0,
                "read-only" | "review" | "research" => 1,
                "standard" | "code" | "ptc" | "federation" | "creator" | "docs" => 2,
                "elevated" => 3,
                "admin" | "full-access" => 4,
                other => {
                    return Err(E::custom(format!(
                        "level: expected an integer 0..={MAX_PRESET_LEVEL} (or a legacy name), got '{other}'"
                    )));
                }
            };
            Ok(Some(level))
        }
    }
    deserializer.deserialize_option(Visitor)
}

/// One agent preset: the plugin composition a session runs under.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preset {
    /// The plugins this preset mounts. The *complete* list, not a delta: an
    /// empty list mounts nothing, and a declaration replaces the shipped list
    /// rather than merging with it.
    pub(crate) plugins: Vec<String>,
    /// Display name. Unset on a shipped preset, whose copy is in the locale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// Display description. Unset on a shipped preset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    /// Roster order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) order: Option<i64>,
    /// Authorization level, 0..=4. Absent DERIVES it from what the preset
    /// actually grants ([`Preset::derived_level`]).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_level"
    )]
    pub(crate) level: Option<u8>,
    /// The permission ceiling this preset grants: read_only,
    /// workspace_write or full_access. The session's permission is capped by
    /// this value; a preset can never raise it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) permission: Option<String>,
    /// The shell sandbox this preset asks for, or none to inherit today's
    /// behaviour (heel whenever the effective permission confines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sandbox: Option<SandboxChoice>,
    /// Read roots, workspace-relative. None inherits the workspace; an empty
    /// list allows no reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) read: Option<Vec<String>>,
    /// Write roots, workspace-relative. None inherits the workspace; an empty
    /// list allows no writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) write: Option<Vec<String>>,
    /// Denied path roots. Always unioned with the baseline and never widened.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) deny: Vec<String>,
    /// Egress allowlist. None inherits the workspace allowlist; an empty list
    /// denies all egress; entries are intersected with the workspace list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) egress: Option<Vec<String>>,
    /// Whether hosted web search is offered. None inherits the model setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) web_search: Option<bool>,
    /// Whether the turn may issue tool calls in parallel. None inherits the
    /// workspace/model setting; Federation sets it true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parallel_tool_calls: Option<bool>,
    /// Whether the turn may delegate work to federation peers. None allows it
    /// (the legacy behaviour); Standard sets it false, Federation true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) distributed_delegate: Option<bool>,
    /// Optional MCP tool allowlist, in namespace_tool form. None allows every
    /// tool of the allowed servers; an empty list allows none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mcp_tools: Option<Vec<String>>,
    /// Binary-shipped Rego module ids. These are trusted by construction and
    /// are combined with the custom policy below.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) builtin_policy: Vec<String>,
    /// Whether a policy refusal is required or advisory. Absent means
    /// required, which is what every older preset declaration meant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) policy_mode: Option<PolicyMode>,
    /// Explicit tool allowlist, or none for every tool the mounted bundles
    /// and the permission mode provide. An empty list mounts no tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tools: Option<Vec<String>>,
    /// Explicit skill allowlist, or none for every enabled skill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) skills: Option<Vec<String>>,
    /// Explicit MCP server allowlist (server namespaces), or none for every
    /// server the pool connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mcps: Option<Vec<String>>,
    /// Explicit installed-extension allowlist (settings ids), or none for
    /// every enabled extension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) extensions: Option<Vec<String>>,
    /// The LLM persona/system prompt this preset applies, or none for the
    /// workspace prompt. When set it replaces the workspace prompt for the
    /// chats that select this preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) system_prompt: Option<String>,
    /// Whether this preset's persona IS the whole system prompt.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) complete: bool,
    /// A Rego module this preset contributes as a policy source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) policy: Option<String>,
    /// Whether the reader trusted this preset to contribute its policy.
    #[serde(default)]
    pub(crate) trusted: bool,
}

impl Preset {
    /// The authorization level in force.
    pub(crate) fn effective_level(&self) -> u8 {
        self.level.unwrap_or_else(|| self.derived_level())
    }

    /// Derive the level from what this preset actually grants.
    pub(crate) fn derived_level(&self) -> u8 {
        let permission = self.permission.as_deref().map(str::trim);
        if permission == Some("danger-full-access") {
            return match self.sandbox {
                Some(SandboxChoice::Heel) => 3,
                _ => 4,
            };
        }
        if self.grants_nothing() {
            return 0;
        }
        if permission == Some("read-only") {
            return 1;
        }
        2
    }

    /// Whether this preset mounts nothing that can act at all.
    fn grants_nothing(&self) -> bool {
        self.plugins.is_empty()
            && self.tools.as_ref().is_none_or(Vec::is_empty)
            && self.mcps.as_ref().is_none_or(Vec::is_empty)
            && self.extensions.as_ref().is_none_or(Vec::is_empty)
            && self.read.as_ref().is_some_and(Vec::is_empty)
            && self.write.as_ref().is_some_and(Vec::is_empty)
            && self.egress.as_ref().is_some_and(Vec::is_empty)
            && self.web_search != Some(true)
    }

    /// Validate every path-scope entry in this declaration.
    pub(crate) fn scope_problem(&self) -> Option<(&'static str, String, String)> {
        let fields: [(&'static str, Option<&Vec<String>>); 3] = [
            ("read", self.read.as_ref()),
            ("write", self.write.as_ref()),
            ("deny", Some(&self.deny)),
        ];
        for (field, entries) in fields {
            let Some(entries) = entries else {
                continue;
            };
            for entry in entries {
                if let Err(why) = agent::policy::validate_scope_entry(entry) {
                    return Some((field, entry.clone(), why));
                }
            }
        }
        None
    }

    /// Render this declaration as a full, annotated TOML template.
    pub(crate) fn to_toml_template(&self) -> String {
        let mut out = String::from(
            "# Custom agent preset. Every field is optional.\n\
             # A commented field is unset and inherits the workspace/default behaviour.\n\
             # Remove an assignment to inherit again. Save the preset, then Save settings.\n\
             \n[preset]\n\n",
        );

        out.push_str("# Display name and one-line description on the roster card.\n");
        push_optional_string(&mut out, "name", self.name.as_deref(), "\"Custom\"");
        push_optional_string(
            &mut out,
            "description",
            self.description.as_deref(),
            "\"What this preset is for.\"",
        );
        out.push_str(
            "# Roster order (lower first) and authorization level 0..=4.\n\
             # 0 inspect: grants nothing. 1 read-only: reads the workspace, no\n\
             # writes, no shell, no local egress. 2 standard: the session tier\n\
             # capped here, workspace writes and a confined shell (standard,\n\
             # federation, creator). 3 elevated: a full-access ceiling with a confined\n\
             # shell. 4 full-access: a full-access ceiling with the shell\n\
             # released. Unset DERIVES the level from these fields.\n",
        );
        push_optional_order(&mut out, self.order);
        push_optional_level(&mut out, self.level);
        out.push('\n');

        out.push_str(
            "# Permission ceiling: read-only | workspace-write | danger-full-access.\n\
             # It caps the session's permission and can never raise it.\n",
        );
        push_optional_string(
            &mut out,
            "permission",
            self.permission.as_deref(),
            "\"read-only\"",
        );
        out.push_str(
            "# Shell sandbox. heel is the only sandbox implementation (a required\n\
             # dependency, with no build flag or fallback); this field chooses\n\
             # whether it is applied. \"heel\" confines commands even under full\n\
             # access. \"none\" runs SHELL commands unconfined (no kernel\n\
             # filesystem confinement and no egress allowlist) and requires\n\
             # permission = \"danger-full-access\" with a full-access session.\n\
             # Unset follows the effective permission. A narrower ceiling refuses\n\
             # sandbox = \"none\" with rule preset-sandbox-widens and keeps the\n\
             # shell confined; file tools keep their own permission and policy\n\
             # checks either way.\n",
        );
        push_optional_string(
            &mut out,
            "sandbox",
            self.sandbox.map(SandboxChoice::as_str),
            "\"heel\"",
        );
        out.push_str(
            "# Path scopes: workspace-relative or absolute paths and globs. Unset\n\
             # inherits the workspace; [] allows none. deny wins over read and\n\
             # write. A literal entry matches itself and everything below it; an\n\
             # entry with * ? [ or { is a glob (e.g. \"src/**/*.rs\"). An invalid\n\
             # entry is a load error naming the field, never a silent default.\n",
        );
        push_optional_list(&mut out, "read", self.read.as_deref(), "[\".\"]");
        push_optional_list(
            &mut out,
            "write",
            self.write.as_deref(),
            "[\"docs\", \"README.md\", \"src/**/*.rs\"]",
        );
        out.push_str("# Always denied, unioned with the baseline's .git/.bsh rules.\n");
        push_list(&mut out, "deny", &self.deny);
        out.push('\n');

        out.push_str("# Complete mounted plugin set: shell, files, plan. [] mounts nothing.\n");
        push_list(&mut out, "plugins", &self.plugins);
        out.push_str(
            "# Tool allowlist. Unset inherits the mounted bundles; [] mounts no tools.\n\
             # Vocabulary: bash, poll_job, kill_job, read_file, write_file, edit_file,\n\
             # list_dir, update_plan, spawn_agent. run_in_background follows bash.\n",
        );
        push_optional_list(
            &mut out,
            "tools",
            self.tools.as_deref(),
            "[\"read_file\", \"list_dir\", \"update_plan\"]",
        );
        out.push('\n');

        out.push_str(
            "# Network policy. Unset inherits the workspace allowlist, which is\n\
             # UNRESTRICTED when the workspace has no .bsh/egress-allowlist file; []\n\
             # denies all local egress even then. A non-empty list is INTERSECTED with\n\
             # the workspace list and never widens it. One rule per entry: an address\n\
             # or CIDR (the strong door, decided on the resolved address), a hostname\n\
             # with an optional leading \"*.\" (the weak door, decided on the name) or a\n\
             # bare port. Hosted web search is governed by web_search below.\n",
        );
        push_optional_list(&mut out, "egress", self.egress.as_deref(), "[]");
        out.push_str(
            "# Hosted web search and parallel tool calls. Unset inherits the\n\
             # model/workspace setting.\n",
        );
        push_optional_bool(&mut out, "web_search", self.web_search, "true");
        push_optional_bool(
            &mut out,
            "parallel_tool_calls",
            self.parallel_tool_calls,
            "false",
        );
        push_optional_bool(
            &mut out,
            "distributed_delegate",
            self.distributed_delegate,
            "true",
        );
        out.push('\n');

        out.push_str(
            "# Allowlists for skills, MCP servers, MCP tools (namespace_tool) and\n\
             # installed extensions. Unset inherits; [] allows none.\n",
        );
        push_optional_list(&mut out, "skills", self.skills.as_deref(), "[\"alpha\"]");
        push_optional_list(&mut out, "mcps", self.mcps.as_deref(), "[\"github\"]");
        push_optional_list(
            &mut out,
            "mcp_tools",
            self.mcp_tools.as_deref(),
            "[\"github_search\"]",
        );
        push_optional_list(
            &mut out,
            "extensions",
            self.extensions.as_deref(),
            "[\"dsh-echo\"]",
        );
        out.push('\n');

        out.push_str("# The LLM persona. Unset keeps the workspace prompt.\n");
        push_optional_text(
            &mut out,
            "system_prompt",
            self.system_prompt.as_deref(),
            "\"You are terse.\"",
        );
        out.push_str(
            "# Use the persona as the WHOLE system prompt: the harness identity,\n\
             # the standing workflow and every tool-guidance section are suppressed,\n\
             # exactly as the reference's complete persona arm does. Off is the\n\
             # default slot composition (identity < persona < workflow).\n",
        );
        push_optional_bool(&mut out, "complete", self.complete.then_some(true), "true");
        out.push('\n');

        out.push_str(
            "# Binary-shipped Rego modules: deny-secrets, read-only, no-shell,\n\
             # no-egress, docs-only, deny-git-writes.\n",
        );
        push_list(&mut out, "builtin_policy", &self.builtin_policy);
        out.push_str(
            "# Custom Rego policy (narrowing only). policy_mode: required | advisory.\n\
             # required + untrusted refuses the preset. advisory records the\n\
             # preset's own refusals in the audit and lets the call proceed; the\n\
             # baseline, the session tier and the workspace policy still refuse.\n",
        );
        push_optional_string(
            &mut out,
            "policy_mode",
            self.policy_mode.map(PolicyMode::as_str),
            "\"advisory\"",
        );
        out.push_str(&format!("trusted = {}\n", self.trusted));
        push_policy(&mut out, self.policy.as_deref());
        out
    }
}

/// One TOML basic string, quoted and escaped by the TOML serializer itself.
fn toml_string(value: &str) -> String {
    toml::Value::String(value.to_string()).to_string()
}

/// One active string array.
fn push_list(out: &mut String, key: &str, values: &[String]) {
    let items: Vec<String> = values.iter().map(|item| toml_string(item)).collect();
    out.push_str(&format!("{key} = [{}]\n", items.join(", ")));
}

/// A set string, or the commented example that documents it.
fn push_optional_string(out: &mut String, key: &str, value: Option<&str>, example: &str) {
    match value {
        Some(value) => out.push_str(&format!("{key} = {}\n", toml_string(value))),
        None => out.push_str(&format!("# {key} = {example}\n")),
    }
}

/// A set array, or the commented example that documents it.
fn push_optional_list(out: &mut String, key: &str, value: Option<&[String]>, example: &str) {
    match value {
        Some(values) => push_list(out, key, values),
        None => out.push_str(&format!("# {key} = {example}\n")),
    }
}

/// A set boolean, or the commented example that documents it.
fn push_optional_bool(out: &mut String, key: &str, value: Option<bool>, example: &str) {
    match value {
        Some(value) => out.push_str(&format!("{key} = {value}\n")),
        None => out.push_str(&format!("# {key} = {example}\n")),
    }
}

/// A set level, or the commented example that documents it.
fn push_optional_level(out: &mut String, value: Option<u8>) {
    match value {
        Some(level) => out.push_str(&format!("level = {level}\n")),
        None => out.push_str("# level = 2\n"),
    }
}

/// A set order, or the commented example that documents it.
fn push_optional_order(out: &mut String, value: Option<i64>) {
    match value {
        Some(value) => out.push_str(&format!("order = {value}\n")),
        None => out.push_str("# order = 100\n"),
    }
}

/// A set string, using a readable literal block when it spans lines.
fn push_optional_text(out: &mut String, key: &str, value: Option<&str>, example: &str) {
    match value {
        Some(text) if text.contains('\n') && !text.contains("'''") => {
            out.push_str(&format!("{key} = '''\n{}\n'''\n", text.trim_end()));
        }
        Some(text) => out.push_str(&format!("{key} = {}\n", toml_string(text))),
        None => out.push_str(&format!("# {key} = {example}\n")),
    }
}

/// A set Rego module as a literal block, or the commented example to copy.
fn push_policy(out: &mut String, policy: Option<&str>) {
    match policy {
        Some(rego) if !rego.contains("'''") => {
            out.push_str(&format!("policy = '''\n{}\n'''\n", rego.trim_end()));
        }
        Some(rego) => out.push_str(&format!("policy = {}\n", toml_string(rego))),
        None => out.push_str(
            "# policy = '''\n\
             # package policy.custom\n\
             #\n\
             # # rule: custom-allow\n\
             # verdict := {\"allow\": true, \"rule\": \"custom-allow\"}\n\
             # '''\n",
        ),
    }
}

/// The presets the binary itself ships, as (id, mounted plugins).
const BUILT_IN_PRESET_IDS: &[&str] = &["standard", "federation", "creator", "read-only"];

/// The canonical id of a preset: the legacy `ptc` name loads as
/// `federation`, so an older settings file keeps its preset.
pub(crate) fn canonical_preset_id(id: &str) -> &str {
    match id.trim() {
        "ptc" => "federation",
        other => other,
    }
}

/// The sensitive path prefixes every shipped narrow preset denies.
fn preset_deny_paths() -> Vec<String> {
    [".git", ".bsh", ".env", "secrets", ".ssh", ".aws"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// The shipped declaration for an id, or none.
pub(crate) fn built_in_preset(id: &str) -> Option<Preset> {
    let id = canonical_preset_id(id);
    let standard_bundles = vec![
        "shell".to_string(),
        "files".to_string(),
        "plan".to_string(),
        "schedule".to_string(),
        "federation".to_string(),
        "surface".to_string(),
    ];
    let standard_guard = || {
        (
            preset_deny_paths(),
            vec!["deny-secrets".to_string(), "deny-git-writes".to_string()],
        )
    };
    match id {
        "standard" => Some(Preset {
            level: Some(2),
            plugins: standard_bundles,
            deny: standard_guard().0,
            builtin_policy: standard_guard().1,
            web_search: Some(true),
            distributed_delegate: Some(false),
            order: Some(10),
            ..Preset::default()
        }),
        "federation" => Some(Preset {
            level: Some(2),
            plugins: standard_bundles,
            deny: standard_guard().0,
            builtin_policy: standard_guard().1,
            web_search: Some(true),
            parallel_tool_calls: Some(true),
            distributed_delegate: Some(true),
            system_prompt: Some(crate::prompts::FEDERATION_PERSONA.to_string()),
            order: Some(20),
            ..Preset::default()
        }),
        "creator" => Some(Preset {
            level: Some(2),
            plugins: standard_bundles,
            deny: standard_guard().0,
            builtin_policy: standard_guard().1,
            web_search: Some(true),
            system_prompt: Some(crate::prompts::CREATOR_PERSONA.to_string()),
            order: Some(40),
            ..Preset::default()
        }),
        "read-only" => Some(Preset {
            level: Some(1),
            permission: Some("read-only".to_string()),
            read: Some(vec![".".to_string()]),
            write: Some(Vec::new()),
            deny: preset_deny_paths(),
            plugins: vec!["files".to_string(), "plan".to_string()],
            tools: Some(vec![
                "get_goal".to_string(),
                "glob".to_string(),
                "grep".to_string(),
                "read_file".to_string(),
                "read_files".to_string(),
                "list_dir".to_string(),
                "update_goal".to_string(),
                "update_plan".to_string(),
            ]),
            skills: Some(Vec::new()),
            mcps: Some(Vec::new()),
            extensions: Some(Vec::new()),
            egress: Some(Vec::new()),
            web_search: Some(false),
            builtin_policy: vec![
                "deny-secrets".to_string(),
                "read-only".to_string(),
                "no-shell".to_string(),
                "no-egress".to_string(),
            ],
            policy_mode: Some(PolicyMode::Required),
            system_prompt: Some(crate::prompts::READ_ONLY_PERSONA.to_string()),
            order: Some(50),
            ..Preset::default()
        }),
        _ => None,
    }
}

/// The providers the binary itself knows how to speak to, as
/// (id, display name, default base URL, default protocol).
pub(crate) const BUILT_IN_PROVIDERS: &[(&str, &str, &str, &str)] = &[
    (
        "deepseek",
        "DeepSeek",
        "https://api.deepseek.com",
        "responses",
    ),
    ("openai", "OpenAI", "https://api.openai.com/v1", "chat"),
    (
        "anthropic",
        "Anthropic",
        "https://api.anthropic.com",
        "anthropic",
    ),
    (
        "nvidia",
        "NVIDIA",
        "https://integrate.api.nvidia.com/v1",
        "chat",
    ),
    (
        "openrouter",
        "OpenRouter",
        "https://openrouter.ai/api/v1",
        "chat",
    ),
];

/// The shipped provider matching an id, as (display name, base URL, protocol).
pub(crate) fn built_in(id: &str) -> Option<(&'static str, &'static str, &'static str)> {
    BUILT_IN_PROVIDERS
        .iter()
        .find(|(candidate, ..)| *candidate == id)
        .map(|(_, name, base_url, protocol)| (*name, *base_url, *protocol))
}

/// Whether a preset id is one the build ships.
pub(crate) fn ships_preset(id: &str) -> bool {
    BUILT_IN_PRESET_IDS.contains(&canonical_preset_id(id))
}

/// The standard an installed package was read as.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum InstalledStandard {
    /// A Codex plugin package.
    Codex,
    /// A DeepSeek Harness package.
    Dsh,
    /// A bare inventory entry, or a package whose markers had not been read
    /// when the record was written. The resolved view replaces this with the
    /// standard the manifest declares whenever the package loads.
    #[default]
    Local,
}

impl InstalledStandard {
    /// The label the disclosure and the market card show.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Dsh => "DeepSeek Harness",
            Self::Local => "Local",
        }
    }
}

/// One entry in the installed extension inventory.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstalledExtension {
    /// The extension id. It names a built-in bundle, or an installed package.
    pub(crate) id: String,
    /// The package name from the manifest, when known (for example
    /// `@scope/name`). For a DSH package this is also the id.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) name: String,
    /// The display name from the manifest, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) display_name: String,
    /// The manifest description, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) description: String,
    /// The manifest version, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) version: String,
    /// The standard the package was installed as.
    #[serde(default)]
    pub(crate) standard: InstalledStandard,
    /// The market source the row came from, for example `dshmarket`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) source_label: String,
    /// The npm spec or `repository#path` the installer was given, for display.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) install_target: String,
    /// The package directory of an installed DSH or Codex extension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
    /// Whether the package directory was copied into BOS's managed extension
    /// root. Only a managed directory is ever deleted on uninstall; a local
    /// package registered in place is the user's and is never removed.
    #[serde(default)]
    pub(crate) managed: bool,
    /// Unix seconds the record was written.
    #[serde(default)]
    pub(crate) installed_at: u64,
    /// Whether the reader approved the third-party commands this package
    /// declares (its MCP servers).
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) trusted: bool,
    /// The package directory the reader approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) trusted_path: Option<String>,
}

impl InstalledExtension {
    /// Whether this package's declared commands may run.
    pub(crate) fn is_trusted(&self) -> bool {
        if !self.trusted {
            return false;
        }
        let Some(path) = self.trusted_root() else {
            return false;
        };
        let Some(current) = self.path_root() else {
            return false;
        };
        path == current
    }

    /// The stored package directory, expanded, when it names one.
    pub(crate) fn path_root(&self) -> Option<std::path::PathBuf> {
        self.path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(crate::caps::expand_path)
    }

    /// The directory the reader approved, expanded, when one is recorded.
    fn trusted_root(&self) -> Option<std::path::PathBuf> {
        self.trusted_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(crate::caps::expand_path)
    }
}

/// One workspace in the registry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceRef {
    /// Stable id, also the key sessions are tagged with.
    pub(crate) id: String,
    /// Display name.
    pub(crate) name: String,
    /// Filesystem root the tools are confined to.
    pub(crate) root: String,
    /// Unix seconds created.
    pub(crate) created_at: u64,
    /// Unix seconds last changed.
    pub(crate) updated_at: u64,
}

/// The commented template `bsh config` writes to the bsh home's `settings.toml`.
pub(crate) const GUI_TEMPLATE: &str = "\
# BSH settings, shared by every workspace on this machine.
#
# The app's panes write this file; hand edits are read again at the next
# launch. Nothing here is active as shipped: an empty file means the built-in
# defaults, so uncomment the example below and fill in the endpoint and the
# model id.
#
# The model configuration in this file is what the window, `bsh tui` and
# `bsh host` all read first. A `host.toml` in the runtime data directory is
# only the fallback for a machine whose file here names no model.
#
# [providers.<id>] is one endpoint and the models it serves. A model sits
# directly under its provider, keyed by the nickname the composer shows, and
# its `model` is the id the API is called with. `[default_model]` is the pair a
# new chat starts with.
#
# [providers.example]
# base_url = \"https://api.example.com/v1\"
#
# [providers.example.fast]
# model = \"example-fast-1\"
#
# [default_model]
# provider = \"example\"
# model = \"fast\"
#
# A nickname containing a dot must be quoted: [providers.example.\"v1.5\"]. An
# OpenAI-compatible endpoint needs nothing else; a provider that speaks another
# wire (or must send no credential) adds `api_mode` or `requires_key = false`
# under its own table.
#
# The credential is never in this file. It is a vault entry: `api_key_vault`
# under the provider names it, and with no id there bsh reads the conventional
# `provider:<id>:api_key` entry.
#
# Everything else - general preferences, presets, MCP servers, skill sources,
# the extension inventory, the workspace registry - is written by the panes, and
# its absence means the defaults.
";

impl GlobalSettings {
    /// Parse the global settings from TOML text.
    pub(crate) fn from_toml(text: &str) -> Result<Self, SettingsError> {
        let settings: Self =
            toml::from_str(text).map_err(|e| SettingsError::Parse(e.to_string()))?;
        settings.validate()?;
        Ok(settings)
    }

    /// The global settings file inside the harness data directory.
    pub(crate) fn path() -> PathBuf {
        super::dir().join("settings.toml")
    }

    /// Write the commented [`GUI_TEMPLATE`] into `directory` as `settings.toml`.
    pub(crate) fn write_template(directory: &Path, force: bool) -> Result<PathBuf, String> {
        let path = directory.join("settings.toml");
        if path.exists() && !force {
            return Err(format!(
                "{} already exists; edit it, or run `bsh config --force` to replace it with the template",
                path.display()
            ));
        }
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?;
        std::fs::write(&path, GUI_TEMPLATE)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(path)
    }

    /// Read the global settings file.
    pub(crate) fn load(path: &Path) -> Result<Self, SettingsError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(SettingsError::Io(e.to_string())),
        }
    }

    /// Write the global settings file, creating its directory.
    pub(crate) fn save(&self, path: &Path) -> Result<(), SettingsError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| SettingsError::Io(e.to_string()))?;
        }
        let text = self.to_toml()?;
        std::fs::write(path, text).map_err(|e| SettingsError::Io(e.to_string()))
    }

    /// Render the global settings as TOML.
    pub(crate) fn to_toml(&self) -> Result<String, SettingsError> {
        toml::to_string_pretty(self)
            .map(|text| super::mcp::inline_server_objects(&text))
            .map_err(|e| SettingsError::Parse(e.to_string()))
    }

    /// Refuse a file whose references cannot be honoured.
    pub(crate) fn validate(&self) -> Result<(), SettingsError> {
        for (id, provider) in &self.providers {
            if provider.base_url.trim().is_empty() {
                return Err(SettingsError::EmptyBaseUrl(id.clone()));
            }
            for (nickname, entry) in &provider.models {
                if entry.model.trim().is_empty() {
                    return Err(SettingsError::EmptyModel(format!("{id}/{nickname}")));
                }
            }
        }
        let mut installed = std::collections::BTreeSet::new();
        for extension in &self.extensions {
            if extension.id.trim().is_empty() {
                return Err(SettingsError::EmptyExtention);
            }
            if !installed.insert(extension.id.clone()) {
                return Err(SettingsError::DuplicateExtention(extension.id.clone()));
            }
        }
        for (id, preset) in &self.presets {
            if let Some(level) = preset.level
                && level > MAX_PRESET_LEVEL
            {
                return Err(SettingsError::InvalidPreset {
                    preset: id.clone(),
                    why: format!("level: expected an integer 0..={MAX_PRESET_LEVEL}, got {level}"),
                });
            }
            if let Some((field, entry, why)) = preset.scope_problem() {
                return Err(SettingsError::InvalidPreset {
                    preset: id.clone(),
                    why: format!("{field}: {entry:?}: {why}"),
                });
            }
        }
        Ok(())
    }

    /// Validate one preset declaration on its own, for the editor's save path.
    pub(crate) fn validate_preset(id: &str, preset: &Preset) -> Result<(), SettingsError> {
        if let Some(level) = preset.level
            && level > MAX_PRESET_LEVEL
        {
            return Err(SettingsError::InvalidPreset {
                preset: id.to_string(),
                why: format!("level: expected an integer 0..={MAX_PRESET_LEVEL}, got {level}"),
            });
        }
        match preset.scope_problem() {
            Some((field, entry, why)) => Err(SettingsError::InvalidPreset {
                preset: id.to_string(),
                why: format!("{field}: {entry:?}: {why}"),
            }),
            None => Ok(()),
        }
    }

    /// Every skill source, migrated and defaulted.
    pub(crate) fn skill_sources(&self) -> Vec<SkillSource> {
        if !self.skill_sources.is_empty() {
            return self.skill_sources.clone();
        }
        match self
            .skills_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
        {
            Some(legacy) => {
                let mut sources = vec![SkillSource {
                    name: source_name_for(legacy),
                    path: legacy.to_string(),
                    enabled: true,
                }];
                for built in default_skill_sources() {
                    if !sources.iter().any(|s| s.path == built.path) {
                        sources.push(built);
                    }
                }
                sources
            }
            None => default_skill_sources(),
        }
    }

    /// Replace the source list outright.
    pub(crate) fn set_skill_sources(&mut self, sources: Vec<SkillSource>) {
        self.skill_sources = sources;
        // The retired field would otherwise keep re-seeding the list on the next
        // read of a file that has already been migrated.
        self.skills_dir = None;
    }

    /// The preset an id names, or none while nothing defines it.
    pub(crate) fn preset(&self, id: &str) -> Option<Preset> {
        let id = canonical_preset_id(id);
        if let Some(declared) = self.presets.get(id) {
            return Some(declared.clone());
        }
        if let Some(contributed) = self.plugin_presets.get(id) {
            return Some(contributed.clone());
        }
        built_in_preset(id)
    }

    /// Every preset id on the roster, shipped ones included, in display order.
    pub(crate) fn preset_ids(&self) -> Vec<String> {
        let mut rows: Vec<(i64, String)> = self
            .presets
            .iter()
            .chain(self.plugin_presets.iter())
            .map(|(id, preset)| (preset.order.unwrap_or(0), id.clone()))
            .collect();
        for id in BUILT_IN_PRESET_IDS {
            if !self.presets.contains_key(*id) && !self.plugin_presets.contains_key(*id) {
                let order = built_in_preset(id)
                    .and_then(|preset| preset.order)
                    .unwrap_or(0);
                rows.push((order, (*id).to_string()));
            }
        }
        rows.sort();
        rows.into_iter().map(|(_, id)| id).collect()
    }

    /// The provider a reference names, with the model entry it points at.
    pub(crate) fn lookup(&self, reference: &ModelRef) -> Option<(&Provider, &ModelEntry)> {
        let provider = self
            .providers
            .get(&reference.provider)
            .or_else(|| self.plugin_providers.get(&reference.provider))?;
        let entry = provider.models.get(&reference.model)?;
        Some((provider, entry))
    }

    /// The provider node an id names, from the reader's tree or a plugin's.
    pub(crate) fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers
            .get(id)
            .or_else(|| self.plugin_providers.get(id))
    }

    /// Whether an id names a provider a plugin contributed.
    pub(crate) fn is_plugin_provider(&self, id: &str) -> bool {
        !self.providers.contains_key(id) && self.plugin_providers.contains_key(id)
    }

    /// The extension id that contributed a provider, when one did.
    pub(crate) fn plugin_provider_owner(&self, id: &str) -> Option<&str> {
        self.plugin_provider_owners.get(id).map(String::as_str)
    }

    /// Whether a provider needs a credential.
    pub(crate) fn provider_requires_key(&self, id: &str) -> bool {
        if self.is_plugin_provider(id) {
            return self.plugin_provider_keys.get(id).copied().unwrap_or(true);
        }
        true
    }

    /// Replace the contributed provider set in one shot.
    pub(crate) fn set_plugin_providers(
        &mut self,
        providers: BTreeMap<String, Provider>,
        keys: BTreeMap<String, bool>,
        owners: BTreeMap<String, String>,
    ) {
        self.plugin_providers = providers;
        self.plugin_provider_keys = keys;
        self.plugin_provider_owners = owners;
    }

    /// Replace the contributed preset set.
    pub(crate) fn set_plugin_presets(&mut self, presets: BTreeMap<String, Preset>) {
        self.plugin_presets = presets;
    }

    /// Every provider id, the reader's first then the contributed ones.
    pub(crate) fn provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.providers.keys().cloned().collect();
        ids.extend(
            self.plugin_providers
                .keys()
                .filter(|id| !self.providers.contains_key(*id))
                .cloned(),
        );
        ids
    }
}

#[cfg(test)]
mod tests {

    /// Production refuses plaintext, unverified, or non-mTLS transports;
    /// development stays permissive.
    #[test]
    fn production_refuses_an_insecure_transport() {
        use super::{FederationSection, SecurityProfile};
        let insecure = FederationSection {
            security: SecurityProfile::Production,
            ..FederationSection::default()
        };
        assert!(insecure.validate_transport().is_err(), "no TLS material");

        let tls = || {
            (
                Some("/ca.pem".to_string()),
                Some("/cert.pem".to_string()),
                Some("/key.pem".to_string()),
            )
        };
        let (ca, cert, key) = tls();
        let plaintext = FederationSection {
            security: SecurityProfile::Production,
            tls_ca: ca.clone(),
            tls_cert: cert.clone(),
            tls_key: key.clone(),
            tls_mtls: true,
            endpoints: vec!["tcp/127.0.0.1:7447".to_string()],
            ..FederationSection::default()
        };
        assert!(
            plaintext.validate_transport().is_err(),
            "a plaintext endpoint is refused in production"
        );

        let no_verify = FederationSection {
            security: SecurityProfile::Production,
            tls_ca: ca.clone(),
            tls_cert: cert.clone(),
            tls_key: key.clone(),
            tls_mtls: true,
            tls_verify_name: Some(false),
            ..FederationSection::default()
        };
        assert!(
            no_verify.validate_transport().is_err(),
            "name verification is required"
        );

        let secure = FederationSection {
            security: SecurityProfile::Production,
            tls_ca: ca,
            tls_cert: cert,
            tls_key: key,
            tls_mtls: true,
            endpoints: vec!["tls/127.0.0.1:7447".to_string()],
            listen: vec!["tls/0.0.0.0:7447".to_string()],
            ..FederationSection::default()
        };
        assert!(secure.validate_transport().is_ok());

        assert!(
            FederationSection::default().validate_transport().is_ok(),
            "development stays permissive"
        );
    }

    /// The remote-work policy refuses an over-budget ask and clamps to its cap.
    #[test]
    fn remote_work_policy_caps_a_peer_request() {
        use super::FederationSection;
        let federation = FederationSection::default();
        assert!(federation.admits_task(20, 200_000, 600_000).is_ok());
        assert!(federation.admits_task(21, 200_000, 600_000).is_err());
        assert!(federation.admits_task(20, 200_001, 600_000).is_err());
        assert!(federation.admits_task(20, 200_000, 600_001).is_err());
        assert!(federation.admits_delegation().is_ok());

        let off = FederationSection {
            remote_work: false,
            ..FederationSection::default()
        };
        assert!(off.admits_task(1, 1, 1).is_err(), "remote work is off");
        assert!(off.admits_delegation().is_err());

        let clamped = federation.clamp_task_budget(99, 999_999, 9_999_999);
        assert_eq!(clamped, (20, 200_000, 600_000));
    }

    #[test]
    fn the_federation_node_is_on_by_default() {
        let settings = crate::settings::Settings::default();
        assert!(
            settings.global.federation.enabled,
            "the node is on out of the box"
        );
        assert!(
            !settings.global.federation.include_remote_tools,
            "but a peer's capabilities are still not offered without opting in"
        );
    }

    #[test]
    fn the_federation_section_reads_the_node_name() {
        let section: FederationSection =
            toml::from_str(r#"node_name = "studio-mac""#).expect("a federation section");
        assert_eq!(section.node_name.as_deref(), Some("studio-mac"));

        let absent: FederationSection = toml::from_str("").expect("a federation section");
        assert_eq!(absent.node_name, None);
    }

    #[test]
    fn the_federation_section_reads_exposed_capabilities() {
        let section: FederationSection = toml::from_str(
            r#"
expose = ["builtin/read_file", "builtin/glob"]
expose_root = "/tmp/root"
"#,
        )
        .expect("a federation section");

        assert_eq!(
            section.expose,
            vec!["builtin/read_file".to_string(), "builtin/glob".to_string()]
        );
        assert_eq!(section.expose_root.as_deref(), Some("/tmp/root"));
    }
    #[test]
    fn the_federation_section_reads_tls_paths() {
        let section: FederationSection = toml::from_str(
            r#"
enabled = true
tls_ca = "/ca.pem"
tls_cert = "/cert.pem"
tls_key = "/key.pem"
tls_mtls = true
"#,
        )
        .expect("a federation section");

        assert!(section.enabled);
        assert_eq!(section.tls_ca.as_deref(), Some("/ca.pem"));
        assert_eq!(section.tls_cert.as_deref(), Some("/cert.pem"));
        assert_eq!(section.tls_key.as_deref(), Some("/key.pem"));
        assert!(section.tls_mtls);
        assert_eq!(section.tls_verify_name, None, "default is verify");
    }
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn a_contributed_preset_is_visible_and_cannot_shadow_a_declared_one() {
        let mut settings = GlobalSettings::default();
        let mut contributed = BTreeMap::new();
        contributed.insert(
            "ext.com.example.reader".to_string(),
            Preset {
                plugins: vec!["files".to_string()],
                name: Some("Reader".to_string()),
                ..Preset::default()
            },
        );
        settings.set_plugin_presets(contributed);
        assert!(
            settings
                .preset_ids()
                .iter()
                .any(|id| id == "ext.com.example.reader")
        );
        assert_eq!(
            settings
                .preset("ext.com.example.reader")
                .and_then(|preset| preset.name),
            Some("Reader".to_string())
        );
        settings.presets.insert(
            "ext.com.example.reader".to_string(),
            Preset {
                plugins: vec!["shell".to_string()],
                ..Preset::default()
            },
        );
        assert_eq!(
            settings
                .preset("ext.com.example.reader")
                .map(|preset| preset.plugins),
            Some(vec!["shell".to_string()])
        );
    }

    const ROOTED: &str = r#"
schema_version = 1

[general]
theme_mode = "dark"
lang = "zh"

[providers.nvidia]
base_url = "http://127.0.0.1:11436/v1"
api_key_vault = "keys/nvidia"

[providers.nvidia."glm-5.3-flash"]
model = "nvidia/z-ai/glm-5.3-flash"
api_mode = "chat"
input_types = ["text", "image"]

[providers.nvidia."kimi-k3"]
model = "nvidia/moonshotai/kimi-k3"

[[extensions]]
id = "shell"

[[workspaces]]
id = "w1"
name = "bsh"
root = "/tmp/bsh"
"#;

    #[test]
    fn a_provider_owns_one_connection_and_many_models() {
        let settings = GlobalSettings::from_toml(ROOTED).expect("parses");
        let provider = settings.providers.get("nvidia").expect("the provider");
        assert_eq!(provider.models.len(), 2, "two models, one connection");
        assert_eq!(provider.base_url, "http://127.0.0.1:11436/v1");
        assert_eq!(provider.api_key_vault.as_deref(), Some("keys/nvidia"));
    }

    /// A document written before the vault landed still parses, but its
    /// plaintext key is never written back and never becomes the credential.
    #[test]
    fn a_legacy_plaintext_key_is_read_then_dropped() {
        let text =
            "[providers.legacy]\nbase_url = \"https://legacy.example\"\napi_key = \"sk-legacy\"\n";
        let settings = GlobalSettings::from_toml(text).expect("the old document parses");
        let provider = settings.providers.get("legacy").expect("the provider");
        assert_eq!(provider.legacy_api_key.as_deref(), Some("sk-legacy"));
        assert_eq!(provider.api_key_vault, None);
        let rendered = settings.to_toml().expect("renders");
        assert!(
            !rendered
                .lines()
                .any(|line| line.trim_start().starts_with("api_key =")),
            "the plaintext field is not written back: {rendered}"
        );
        assert!(!rendered.contains("sk-legacy"));
    }

    #[test]
    fn a_quoted_leaf_key_holds_a_dotted_nickname() {
        let settings = GlobalSettings::from_toml(ROOTED).expect("parses");
        let entry = settings
            .providers
            .get("nvidia")
            .and_then(|p| p.models.get("glm-5.3-flash"))
            .expect("the dotted nickname survives quoting");
        assert_eq!(entry.model, "nvidia/z-ai/glm-5.3-flash");
        assert_eq!(entry.api_mode.as_deref(), Some("chat"));
    }

    #[test]
    fn a_model_without_input_types_is_undeclared_not_empty() {
        let settings = GlobalSettings::from_toml(ROOTED).expect("parses");
        let entry = settings
            .providers
            .get("nvidia")
            .and_then(|p| p.models.get("kimi-k3"))
            .expect("the second model");
        assert_eq!(
            entry.input_types, None,
            "undeclared reads as permissive; an empty list would read as text-only"
        );
    }

    #[test]
    fn a_provider_descriptor_may_declare_an_anonymous_lane() {
        let provider: Provider = serde_json::from_str(
            r#"{"name":"Open","base_url":"http://127.0.0.1:1/v1","requires_key":false,"one":{"model":"one"}}"#,
        )
        .expect("the descriptor parses");
        assert_eq!(
            provider.requires_key,
            Some(false),
            "a package's keyless lane survives the descriptor parse"
        );
        assert_eq!(provider.models.len(), 1, "requires_key is not a model");
        let key_bearing: Provider =
            serde_json::from_str(r#"{"base_url":"http://x","one":{"model":"one"}}"#)
                .expect("the descriptor parses");
        assert_eq!(
            key_bearing.requires_key, None,
            "absent stays key-bearing, the safe default"
        );
    }

    #[test]
    fn a_root_key_written_after_a_table_header_is_refused() {
        let text = "[general]\nlang = \"zh\"\nmcp_servers = []\n";
        assert!(
            matches!(
                GlobalSettings::from_toml(text),
                Err(SettingsError::Parse(_))
            ),
            "without this refusal the key vanishes into [general] and the list \
             silently reads as empty, which is exactly how a hand-written file \
             loses its MCP servers"
        );
    }

    #[test]
    fn a_repeated_provider_id_is_a_parse_error() {
        let text = "[providers.nvidia]\nbase_url = \"http://a\"\n\n[providers.nvidia]\nbase_url = \"http://b\"\n";
        assert!(
            matches!(
                GlobalSettings::from_toml(text),
                Err(SettingsError::Parse(_))
            ),
            "one node per provider id"
        );
    }

    #[test]
    fn a_leaf_without_a_model_id_is_refused() {
        let text = "[providers.nvidia]\nbase_url = \"http://a\"\n\n[providers.nvidia.glm]\napi_mode = \"chat\"\n";
        assert_eq!(
            GlobalSettings::from_toml(text),
            Err(SettingsError::EmptyModel("nvidia/glm".to_string())),
            "the nickname is display, the model id is the payload"
        );
    }

    #[test]
    fn a_provider_without_a_base_url_is_refused() {
        let text = "[providers.nvidia]\napi_key = \"k\"\n";
        assert_eq!(
            GlobalSettings::from_toml(text),
            Err(SettingsError::EmptyBaseUrl("nvidia".to_string()))
        );
    }

    #[test]
    fn an_empty_file_is_the_fresh_install() {
        let settings = GlobalSettings::from_toml("").expect("an empty file is legal");
        assert!(
            settings.providers.is_empty(),
            "a fresh install ships nothing"
        );
        assert!(settings.workspaces.is_empty(), "and registers no workspace");
        assert_eq!(
            settings.general.theme_mode, "system",
            "the machine preferences still carry their defaults"
        );
    }

    /// The sidebar font size is its own optional setting: an older document
    /// without it loads, an unset value never writes the key, and a value a
    /// newer build wrote still loads.
    #[test]
    fn the_sidebar_font_size_does_not_follow_the_content_size() {
        let settings = GlobalSettings::from_toml("[general]\ncontent_font_size = 20\n")
            .expect("a general section parses");
        assert_eq!(settings.general.content_font_size, 20);
        assert_eq!(
            settings.general.sidebar_font_size, None,
            "the sidebar keeps its shipped default"
        );
        let written = settings.to_toml().expect("serializes");
        assert!(
            !written.contains("sidebar_font_size"),
            "an unset sidebar font size is not written, so older builds still read the file"
        );
        let newer = GlobalSettings::from_toml("[general]\nsidebar_font_size = 17\n")
            .expect("a newer field parses");
        assert_eq!(newer.general.sidebar_font_size, Some(17));
    }

    /// An older document that predates the sidebar font size still loads and
    /// keeps every field it carries; the new optional key stays absent on write.
    #[test]
    fn an_older_document_without_the_sidebar_font_size_still_loads() {
        let mut old = GlobalSettings::default();
        old.general.theme_mode = "dark".to_string();
        old.general.lang = "zh".to_string();
        old.general.content_font_size = 18;
        old.general.ui_font_family = "Helvetica".to_string();
        let text = old.to_toml().expect("serializes");
        assert!(
            !text.contains("sidebar_font_size"),
            "the optional sidebar size is not written while unset"
        );
        let loaded = GlobalSettings::from_toml(&text).expect("an older document still loads");
        assert_eq!(loaded.general.theme_mode, "dark");
        assert_eq!(loaded.general.lang, "zh");
        assert_eq!(loaded.general.content_font_size, 18);
        assert_eq!(loaded.general.ui_font_family, "Helvetica");
        assert_eq!(loaded.general.sidebar_font_size, None);
    }

    #[test]
    fn a_reference_that_no_longer_resolves_is_none() {
        let settings = GlobalSettings::from_toml(ROOTED).expect("parses");
        let live = ModelRef {
            provider: "nvidia".to_string(),
            model: "kimi-k3".to_string(),
        };
        assert!(settings.lookup(&live).is_some());
        let gone = ModelRef {
            provider: "nvidia".to_string(),
            model: "retired".to_string(),
        };
        assert!(
            settings.lookup(&gone).is_none(),
            "an unresolvable session must say so, never fall back"
        );
        let no_provider = ModelRef {
            provider: "openrouter".to_string(),
            model: "kimi-k3".to_string(),
        };
        assert!(settings.lookup(&no_provider).is_none());
    }

    /// The master preset switch: absent means ENABLED (so every file written
    /// before the field existed keeps applying its preset), an explicit false
    /// survives a save/load restart, and turning it back on writes the field
    /// away so the file reads exactly like a fresh one.
    #[test]
    fn the_presets_switch_defaults_to_enabled_and_survives_a_restart() {
        let fresh = GlobalSettings::from_toml("").expect("an empty file parses");
        assert_eq!(fresh.general.presets_enabled, None);
        assert!(
            fresh.general.presets_active(),
            "a fresh settings file defaults to enabled"
        );
        // An older file that names no field is enabled for the same reason.
        let old = GlobalSettings::from_toml("[general]\nlang = \"zh\"\n").expect("parses");
        assert!(old.general.presets_active());

        let mut switched_off = fresh;
        switched_off.general.presets_enabled = Some(false);
        let text = switched_off.to_toml().expect("renders");
        assert!(
            text.contains("presets_enabled = false"),
            "the switch is written where a reader can see it:\n{text}"
        );
        let path = scratch("presets-switch").join("settings.toml");
        switched_off.save(&path).expect("saves");
        let reloaded = GlobalSettings::load(&path).expect("loads");
        assert_eq!(reloaded.general.presets_enabled, Some(false));
        assert!(
            !reloaded.general.presets_active(),
            "the flag survives a restart"
        );
        // The preset DECLARATIONS are still loaded and validated while off, so
        // the reader can fix a broken one.
        assert_eq!(reloaded.default_preset, "standard");
        assert!(reloaded.preset("read-only").is_some());

        // On again is ABSENT again: the file reads like a fresh install.
        let mut switched_on = reloaded;
        switched_on.general.presets_enabled = None;
        let text = switched_on.to_toml().expect("renders");
        assert!(
            !text.contains("presets_enabled"),
            "an enabled file carries no switch field:\n{text}"
        );
        assert_eq!(
            GlobalSettings::from_toml(&text).expect("re-parses"),
            switched_on
        );
    }

    /// The sandbox master switch, with the same three properties the preset
    /// switch has: absent means ON, an explicit false survives a restart, and
    /// turning it back on writes the field away so an enabled file is
    /// byte-identical in meaning to a fresh one.
    #[test]
    fn the_sandbox_switch_defaults_to_on_and_survives_a_restart() {
        let fresh = GlobalSettings::from_toml("").expect("an empty file parses");
        assert_eq!(fresh.general.sandbox_enabled, None);
        assert!(
            fresh.general.sandbox_active(),
            "a fresh settings file applies the sandbox"
        );
        // An older file that names no field applies it for the same reason.
        let old = GlobalSettings::from_toml("[general]\nlang = \"zh\"\n").expect("parses");
        assert!(old.general.sandbox_active());

        let mut switched_off = fresh;
        switched_off.general.sandbox_enabled = Some(false);
        let text = switched_off.to_toml().expect("renders");
        assert!(
            text.contains("sandbox_enabled = false"),
            "the switch is written where a reader can see it:\n{text}"
        );
        let path = scratch("sandbox-switch").join("settings.toml");
        switched_off.save(&path).expect("saves");
        let reloaded = GlobalSettings::load(&path).expect("loads");
        assert_eq!(reloaded.general.sandbox_enabled, Some(false));
        assert!(
            !reloaded.general.sandbox_active(),
            "the switch survives a restart"
        );
        // The PRESET switch is a different fact and is untouched by this one.
        assert!(
            reloaded.general.presets_active(),
            "turning the sandbox off must not turn presets off"
        );

        // On again is ABSENT again: the file reads like a fresh install.
        let mut switched_on = reloaded;
        switched_on.general.sandbox_enabled = None;
        let text = switched_on.to_toml().expect("renders");
        assert!(
            !text.contains("sandbox_enabled"),
            "an enabled file carries no switch field:\n{text}"
        );
        assert_eq!(
            GlobalSettings::from_toml(&text).expect("re-parses"),
            switched_on
        );
    }

    #[test]
    fn the_global_file_round_trips() {
        let settings = GlobalSettings::from_toml(ROOTED).expect("parses");
        let text = settings.to_toml().expect("renders");
        assert_eq!(
            GlobalSettings::from_toml(&text).expect("re-parses"),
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

    /// The window's template is a valid document that leaves every setting at
    /// its default, so a machine configured from a terminal and one that opened
    /// the window resolve the same configuration until a line is filled in.
    #[test]
    fn the_settings_template_parses_as_the_defaults() {
        let parsed = GlobalSettings::from_toml(GUI_TEMPLATE).expect("the template parses");
        assert_eq!(parsed, GlobalSettings::default());
        // Nothing is live: the example is commented out, so no provider exists
        // to fail at its first request.
        assert!(parsed.providers.is_empty());
        assert!(parsed.default_model.is_none());
        // The example is still there to be uncommented.
        assert!(GUI_TEMPLATE.contains("[providers.example]"), "the example");
        assert!(GUI_TEMPLATE.contains("[default_model]"), "the default pair");
    }

    /// The template lands where the window reads it, creates the directory on a
    /// machine that has never run the app, and never replaces a file the panes
    /// already maintain.
    #[test]
    fn the_settings_template_is_written_once_and_kept() {
        let home = scratch("gui-template");
        let path = GlobalSettings::write_template(&home, false).expect("a fresh home takes it");
        assert_eq!(path, home.join("settings.toml"));
        assert_eq!(
            std::fs::read_to_string(&path).expect("the template was written"),
            GUI_TEMPLATE
        );
        // What was written then loads: the reader can edit it in place.
        assert!(GlobalSettings::load(&path).is_ok());

        let refused = GlobalSettings::write_template(&home, false)
            .expect_err("an existing settings.toml is not replaced");
        assert!(refused.contains("already exists"), "{refused}");
        std::fs::write(&path, "[default_model]\nprovider = \"mine\"\n")
            .expect("the reader edited the file");
        assert!(GlobalSettings::write_template(&home, false).is_err());
        GlobalSettings::write_template(&home, true).expect("--force replaces it");
        assert_eq!(
            std::fs::read_to_string(&path).expect("the template was written"),
            GUI_TEMPLATE
        );
    }

    /// One of every surface the global file carries, so a dropped field shows.
    const RICH: &str = r#"
schema_version = 1
skills_dir = "~/.bos/skills"
mcp_servers = []
default_preset = "tight"

[general]
theme_mode = "dark"
lang = "zh"
content_font_size = 16
content_width = 900
sidebar_width = 300
transcript_view = "compact"
link_opening = "new-tab"
composer_enter = "steer"
performance_usage = "compact"
developer_tools = false
presets_enabled = false
sandbox_enabled = false
session_sort = "name"
active_workspace = "w1"

[providers.nvidia]
base_url = "https://integrate.api.nvidia.com/v1"
api_key_vault = "keys/nvidia"

  [providers.nvidia."glm-5.3-flash"]
  model = "zai-org/glm-5.3-flash"
  api_mode = "chat"
  reasoning_effort = "high"
  input_types = ["text", "image"]

[presets.tight]
plugins = ["shell"]
name = "Tight"
description = "as small as it gets"
order = 3

[[extensions]]
id = "shell"

[[workspaces]]
id = "w1"
name = "bsh"
root = "/tmp/bsh"
created_at = 1
updated_at = 2
"#;

    #[test]
    fn an_absent_global_file_is_a_fresh_install() {
        let path = scratch("absent").join("settings.toml");
        let loaded = GlobalSettings::load(&path).expect("absence is not an error");
        assert_eq!(loaded, GlobalSettings::default());
        assert!(
            loaded.providers.is_empty(),
            "a fresh install ships no endpoint, so the first launch must not invent one"
        );
        assert_eq!(
            loaded.default_preset, "standard",
            "but it does ship a preset default, so a session always has a composition"
        );
        assert!(!path.exists(), "reading must not create the file it read");
    }

    /// An installed market plugin keeps its package path through the file, so a
    /// restart still knows what to load.
    #[test]
    fn an_installed_extension_path_round_trips() {
        let mut settings = GlobalSettings::default();
        settings.extensions.push(InstalledExtension {
            id: "codex-deploy".to_string(),
            name: "codex-deploy".to_string(),
            display_name: "Codex Deploy".to_string(),
            description: "Deploys things in tests.".to_string(),
            version: "0.4.0".to_string(),
            standard: InstalledStandard::Codex,
            source_label: "Codex Marketplace".to_string(),
            install_target: "github.example/codex-deploy#plugins/deploy".to_string(),
            path: Some("/tmp/codex-deploy".to_string()),
            managed: true,
            installed_at: 1_700_000_000,
            trusted: false,
            trusted_path: None,
        });
        settings
            .market_indexes
            .push("https://market.example/plugins.json".to_string());
        let text = settings.to_toml().expect("the document");
        assert!(text.contains("[[extensions]]"), "{text}");
        assert!(text.contains("path = \"/tmp/codex-deploy\""), "{text}");
        assert!(
            text.contains("https://market.example/plugins.json"),
            "{text}"
        );
        let read = GlobalSettings::from_toml(&text).expect("it parses back");
        assert_eq!(read.extensions, settings.extensions);
        assert_eq!(read.market_indexes, settings.market_indexes);
    }

    /// An inventory written before the record carried metadata still parses.
    /// The only authoritative field - the path - survives; everything else
    /// defaults and is re-derived from the package on first use, and the
    /// workspace disabled list (not the record) decides whether it is on.
    #[test]
    fn a_legacy_id_and_path_extension_still_loads() {
        let text = "[[extensions]]\nid = \"shell\"\npath = \"/tmp/shell\"\n";
        let settings = GlobalSettings::from_toml(text).expect("the old document parses");
        let entry = &settings.extensions[0];
        assert_eq!(entry.id, "shell");
        assert_eq!(entry.path.as_deref(), Some("/tmp/shell"));
        assert_eq!(entry.name, "");
        assert_eq!(entry.version, "");
        assert_eq!(entry.standard, InstalledStandard::Local);
        assert!(!entry.managed, "an old entry is not assumed managed");
        assert_eq!(entry.installed_at, 0);
        assert!(!entry.is_trusted(), "an old record loads untrusted");
    }

    /// A fresh record is untrusted, and the flag is written only once someone
    /// trusts a package: the document keeps the pre-trust shape until then.
    #[test]
    fn an_extension_is_untrusted_until_the_flag_is_written() {
        let mut settings = GlobalSettings::default();
        settings.extensions.push(InstalledExtension {
            id: "mcp-fixture".to_string(),
            path: Some("/tmp/mcp-fixture".to_string()),
            ..InstalledExtension::default()
        });
        assert!(!settings.extensions[0].is_trusted());
        let text = settings.to_toml().expect("the document");
        assert!(
            !text.contains("trusted"),
            "an untrusted record does not write the field: {text}"
        );

        settings.extensions[0].trusted = true;
        settings.extensions[0].trusted_path = Some("/tmp/mcp-fixture".to_string());
        assert!(settings.extensions[0].is_trusted());
        let text = settings.to_toml().expect("the document");
        assert!(text.contains("trusted = true"), "{text}");
        assert!(
            text.contains("trusted_path = \"/tmp/mcp-fixture\""),
            "{text}"
        );
        let read = GlobalSettings::from_toml(&text).expect("it parses back");
        assert!(read.extensions[0].is_trusted());
    }

    /// Trust is bound to the approved directory: repointing the record at
    /// another package makes it untrusted again, even if the flag survives.
    #[test]
    fn moving_an_extension_clears_its_trust() {
        let mut entry = InstalledExtension {
            id: "mcp-fixture".to_string(),
            path: Some("/tmp/mcp-fixture-source".to_string()),
            trusted: true,
            trusted_path: Some("/tmp/mcp-fixture-source".to_string()),
            ..InstalledExtension::default()
        };
        assert!(entry.is_trusted(), "the premise: trusted at its path");
        entry.path = Some("/tmp/mcp-fixture-other".to_string());
        assert!(
            !entry.is_trusted(),
            "a path change is a different package to approve"
        );
        entry.path = None;
        assert!(!entry.is_trusted(), "a record with no path is untrusted");
        entry.path = Some("/tmp/mcp-fixture-source".to_string());
        assert!(entry.is_trusted(), "the original approval still holds");
    }

    #[test]
    fn the_global_path_is_the_settings_file_in_the_data_directory() {
        assert_eq!(
            GlobalSettings::path(),
            crate::settings::dir().join("settings.toml")
        );
    }

    /// A provider whose wire is not the shipped shape is a settings edit, not
    /// a recompile: the Tavily section from the settings spec parses, and the
    /// fields the tool asks are exactly the ones the section names.
    #[test]
    fn a_tavily_web_search_section_parses_and_keeps_its_shape() {
        let text = r#"
schema_version = 1

[web_search]
base_url = "https://api.tavily.com"
results_per_search = 5
method = "POST"
path = "search"
query_key = "query"
count_key = ""
snippet_key = "content"
date_key = "published_date"

[web_search.body]
search_depth = "advanced"
"#;
        let settings = GlobalSettings::from_toml(text).expect("the section parses");
        let section = &settings.web_search;
        assert_eq!(section.base_url, "https://api.tavily.com");
        assert_eq!(section.results_per_search, 5);
        assert_eq!(section.method, "POST");
        assert_eq!(section.count_key, "", "Tavily defines no count field");
        assert_eq!(section.snippet_key, "content");
        assert_eq!(section.date_key, "published_date");
        assert_eq!(
            section
                .body
                .get("search_depth")
                .and_then(serde_json::Value::as_str),
            Some("advanced")
        );
        // And an absent section is the shipped wire: defaults, not zeros.
        let defaults = GlobalSettings::from_toml("schema_version = 1").expect("bare parses");
        assert_eq!(
            defaults.web_search,
            WebSearchSection::default(),
            "a file that names no shape speaks the shipped wire"
        );
    }

    #[test]
    fn the_global_file_round_trips_through_the_disk() {
        let original = GlobalSettings::from_toml(RICH).expect("the fixture parses");
        let path = scratch("round-trip").join("nested").join("settings.toml");
        original.save(&path).expect("saves, creating the directory");
        assert!(path.exists(), "save must create its directory");
        let reloaded = GlobalSettings::load(&path).expect("loads");
        assert_eq!(
            reloaded, original,
            "a save/load round trip must not lose a field"
        );
    }

    /// One TOML file wrapper, so a template can be parsed as the editor does.
    #[derive(Debug, serde::Deserialize)]
    struct TemplateFile {
        preset: Preset,
    }

    /// The editor's template documents every field, and a fully populated
    /// declaration survives a render/parse round trip. Multi-line strings
    /// normalize their trailing newline by construction.
    #[test]
    fn the_preset_template_lists_every_field_and_round_trips() {
        let preset = Preset {
            plugins: vec!["shell".to_string(), "files".to_string()],
            name: Some("Full".to_string()),
            description: Some("All fields set".to_string()),
            order: Some(7),
            level: Some(2),
            permission: Some("workspace-write".to_string()),
            sandbox: Some(SandboxChoice::Heel),
            read: Some(vec![".".to_string()]),
            write: Some(vec!["docs".to_string()]),
            deny: vec![".git".to_string()],
            egress: Some(vec!["1.2.3.4".to_string()]),
            web_search: Some(false),
            parallel_tool_calls: Some(true),
            distributed_delegate: Some(true),
            mcp_tools: Some(vec!["github_search".to_string()]),
            builtin_policy: vec!["deny-secrets".to_string()],
            policy_mode: Some(PolicyMode::Advisory),
            tools: Some(vec!["read_file".to_string(), "spawn_agent".to_string()]),
            skills: Some(vec!["alpha".to_string()]),
            mcps: Some(vec!["github".to_string()]),
            extensions: Some(vec!["dsh-echo".to_string()]),
            system_prompt: Some("You are terse.\nAnswer briefly.".to_string()),
            complete: true,
            policy: Some(
                "package policy.custom\n\n# rule: custom-allow\nverdict := {\"allow\": true, \"rule\": \"custom-allow\"}\n"
                    .to_string(),
            ),
            trusted: true,
        };
        let text = preset.to_toml_template();
        for key in [
            "name",
            "description",
            "order",
            "level",
            "permission",
            "sandbox",
            "read",
            "write",
            "deny",
            "plugins",
            "tools",
            "egress",
            "web_search",
            "parallel_tool_calls",
            "skills",
            "mcps",
            "mcp_tools",
            "extensions",
            "system_prompt",
            "complete",
            "builtin_policy",
            "policy_mode",
            "trusted",
            "policy",
        ] {
            assert!(
                text.lines().any(|line| {
                    line.trim_start_matches("# ")
                        .trim_start()
                        .starts_with(&format!("{key} ="))
                }),
                "the template must document {key}:\n{text}"
            );
        }
        let parsed: TemplateFile = toml::from_str(&text).expect("the template parses");
        let normalized =
            |value: &Option<String>| value.as_ref().map(|text| format!("{}\n", text.trim_end()));
        let mut expected = preset.clone();
        expected.system_prompt = normalized(&preset.system_prompt);
        expected.policy = normalized(&preset.policy);
        assert_eq!(parsed.preset, expected, "the template round-trips:\n{text}");
    }

    /// A commented field is what keeps "inherit" intact: a default preset
    /// renders every optional field as a comment, and parses back unchanged.
    #[test]
    fn the_preset_template_keeps_unset_fields_unset() {
        let preset = Preset::default();
        let text = preset.to_toml_template();
        for key in [
            "name",
            "description",
            "order",
            "level",
            "permission",
            "sandbox",
            "read",
            "write",
            "egress",
            "web_search",
            "parallel_tool_calls",
            "mcp_tools",
            "policy_mode",
            "tools",
            "skills",
            "mcps",
            "extensions",
            "system_prompt",
            "complete",
            "policy",
        ] {
            assert!(
                text.lines()
                    .any(|line| line.trim_start().starts_with(&format!("# {key} ="))),
                "an unset {key} must stay a commented example:\n{text}"
            );
        }
        for key in ["plugins", "deny", "builtin_policy", "trusted"] {
            assert!(
                text.lines()
                    .any(|line| line.trim_start().starts_with(&format!("{key} ="))),
                "{key} has a concrete default and must be active:\n{text}"
            );
        }
        let parsed: TemplateFile = toml::from_str(&text).expect("the template parses");
        assert_eq!(parsed.preset, preset);
    }

    /// A sandbox value outside the two names is a LOAD error naming the field.
    #[test]
    fn a_malformed_sandbox_value_is_a_load_error_naming_the_field() {
        let text = "[presets.custom]\nplugins = []\nsandbox = \"seatbelt\"\n";
        let error = GlobalSettings::from_toml(text).expect_err("seatbelt is not a sandbox");
        let message = error.to_string();
        assert!(message.contains("sandbox"), "{message}");
        assert!(message.contains("seatbelt"), "{message}");
        assert!(
            message.contains("heel") && message.contains("none"),
            "the error names both accepted values: {message}"
        );

        // The preset editor's own wrapper parses the same field, so its error
        // carries the same field name rather than a bare enum message.
        let editor = toml::from_str::<TemplateFile>("[preset]\nsandbox = \"seatbelt\"\n")
            .expect_err("the editor refuses the same value");
        let message = editor.to_string();
        assert!(message.contains("sandbox"), "{message}");
        assert!(message.contains("seatbelt"), "{message}");
    }

    /// The governed capability path is opt-in until live extension tools and
    /// sync-tool compatibility are folded into it; an explicit true enables it.
    #[test]
    fn the_governed_capability_registry_is_opt_in() {
        assert!(!GlobalSettings::default().general.capability_registry);
        let empty = GlobalSettings::from_toml("").expect("an empty global file");
        assert!(!empty.general.capability_registry);
        let opted_in = GlobalSettings::from_toml("[general]\ncapability_registry = true\n")
            .expect("an explicit opt-in");
        assert!(opted_in.general.capability_registry);
    }

    #[test]
    fn the_rendered_global_toml_reparses_to_the_same_value() {
        let original = GlobalSettings::from_toml(RICH).expect("the fixture parses");
        let text = original.to_toml().expect("renders");
        let reparsed =
            GlobalSettings::from_toml(&text).expect("its own output must be valid input");
        assert_eq!(
            reparsed, original,
            "a field that renders under one name and parses under another would vanish"
        );
    }

    /// The saved file says which server owns an environment.
    #[test]
    fn the_saved_file_binds_each_environment_to_its_own_server() {
        let positional = r#"
[[mcp_servers]]
name = "exa"
command = "npx"

[mcp_servers.env]
PROXY_URL = "http://127.0.0.1:9981"
USE_PROXY = "true"

[[mcp_servers]]
name = "zgrep"
command = "zg"
"#;
        let settings =
            GlobalSettings::from_toml(positional).expect("the positional shape still reads");
        let text = settings.to_toml().expect("renders");
        assert!(
            !text.contains("[mcp_servers.env]"),
            "a server's environment is not a section below the list:\n{text}"
        );
        assert!(
            text.contains("env = {"),
            "it is written inside the block that owns it:\n{text}"
        );
        assert_eq!(
            GlobalSettings::from_toml(&text).expect("re-parses"),
            settings,
            "the inline shape is the same configuration"
        );
    }
}
