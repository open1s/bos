//! The settings dialog.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{
    Input, InputContentType, InputEvent, InputState, Textarea, TextareaState,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use agent::extensions::ExtensionStandard;
use agent::policy::EgressRuleSet;

use super::shell::{ModelRowEditor, ModelsAddRoute, PresetEditor, SettingsToast, Shell};
use super::{DivExt, IconName, hairline_all, hairline_bottom, hairline_top, icon, txt};
use crate::i18n::{Lang, tr, tr_args};
use crate::settings::Settings;
// One capacity parser for the dialog and the Host: a terminal write must accept
// exactly the spellings this form accepts.
use crate::settings::mcp::{
    McpScope, McpServer, McpTransport, format_env, format_headers, join_args, parse_env,
    parse_headers, split_args, split_command_line,
};
use crate::settings::parse_capacity;
use crate::settings::resolve::DiscoveredSkill;
use crate::theme;

/// How long the Extensions pane waits on one market install before it frees the
/// row again. The download bounds itself with its stall timeout; this is the
/// backstop that keeps a stuck install from holding the label forever.
const INSTALL_DEADLINE_SECS: u64 = 600;

/// The rail, in display order; the index is the section number narrowest the
/// state stores. Public within the crate so the command line can deep-link.
pub(crate) const SECTIONS: [&str; 19] = [
    "settings.account",
    "settings.vault",
    "settings.general",
    "settings.models",
    "settings.tools",
    "settings.plugin-inventory",
    "settings.shell",
    "settings.agent-loop",
    "settings.mcp",
    "settings.archived-sessions",
    "settings.global.workspaces",
    "settings.context",
    "settings.agent-presets",
    "settings.plugins",
    "settings.automation",
    "settings.policy",
    "settings.web-search",
    "settings.extensions",
    "settings.decision",
];

/// The rail's cells: the reference's five, plus the Vault and Web search.
pub(crate) const NAV: [&str; 9] = [
    "account",
    "vault",
    "general",
    "models",
    "web-search",
    "agent-loop",
    "extensions",
    "agent-presets",
    "decision",
];

/// The host the shortcut row's key labels are drawn for.
fn host_operating_system() -> gpui_kit::OperatingSystem {
    match std::env::consts::OS {
        "macos" => gpui_kit::OperatingSystem::Mac,
        "windows" => gpui_kit::OperatingSystem::Windows,
        "linux" => gpui_kit::OperatingSystem::Linux,
        "freebsd" => gpui_kit::OperatingSystem::FreeBsd,
        "ios" => gpui_kit::OperatingSystem::Ios,
        "android" => gpui_kit::OperatingSystem::Android,
        _ => gpui_kit::OperatingSystem::Unknown,
    }
}

/// gpui-pre's gradient stops want 0xRRGGBBAA, while theme colours are 0xRRGGBB.
fn settings_opaque(color: u32) -> Rgba {
    rgba((color << 8) | 0xFF)
}

/// The instant the settings document was last written, for the Account page's
/// one activity row. A missing file means there is nothing to date yet.
pub(crate) fn settings_activity_at() -> Option<u64> {
    std::fs::metadata(crate::settings::settings_path())
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

/// The hero glyph, tint and decorative glyph for one settings section.
fn settings_hero_meta(section: usize) -> (IconName, u32, IconName) {
    const VIOLET: u32 = 0x7C5CFC;
    const AMBER: u32 = 0xE8912D;
    const TEAL: u32 = 0x0E9F9F;
    match section {
        0 => (IconName::User, theme::accent(), IconName::ShieldCheck),
        1 => (IconName::ShieldCheck, 0x3B82F6, IconName::Lock),
        2 => (IconName::Settings, 0x64748B, IconName::SlidersHorizontal),
        3 => (IconName::Box, VIOLET, IconName::Sparkles),
        // The same glyph and tint the built-in inventory row uses: one pane, one
        // identity, whichever door the reader came through.
        7 => (IconName::RefreshCw, theme::warn(), IconName::RotateCw),
        16 => (IconName::Globe, TEAL, IconName::Search),
        17 => (IconName::Puzzle, AMBER, IconName::Boxes),
        18 => (IconName::SlidersHorizontal, 0x0EA5E9, IconName::Sparkles),
        12 => (IconName::Sparkles, 0x8B5CF6, IconName::Wand),
        _ => (
            IconName::PanelsTopLeft,
            theme::accent(),
            IconName::PanelsTopLeft,
        ),
    }
}

/// The rail cell's glyph and subtitle, by section index.
fn nav_meta(index: usize) -> (IconName, &'static str) {
    match index {
        0 => (IconName::User, "settings.accountSub"),
        1 => (IconName::ShieldCheck, "settings.vaultSub"),
        2 => (IconName::Settings, "settings.generalSub"),
        3 => (IconName::Box, "settings.modelsSub"),
        7 => (IconName::RefreshCw, "settings.agentLoopSub"),
        16 => (IconName::Globe, "settings.webSearchSub"),
        17 => (IconName::Puzzle, "settings.extensionsSub"),
        18 => (IconName::SlidersHorizontal, "settings.decisionSub"),
        12 => (IconName::Sparkles, "settings.agentPresetsSub"),
        _ => (IconName::PanelsTopLeft, "settings.accountSub"),
    }
}

pub(crate) fn section_index(id: &str) -> Option<usize> {
    SECTIONS.iter().position(|key| {
        let trimmed = key
            .strip_prefix("settings.global.")
            .or_else(|| key.strip_prefix("settings."))
            .unwrap_or(key);
        trimmed == id
    })
}

/// Whether a tool or skill row matches the pane's filter query.
fn cap_matches(query: &str, cap: &crate::caps::CapInfo) -> bool {
    crate::state::matches(query, &cap.name)
        || crate::state::matches(query, &cap.category)
        || crate::state::matches(query, &cap.description)
}

/// The text fields the panes edit.
pub(crate) struct SettingsInputs {
    system_prompt: Entity<InputState>,
    budget: Entity<InputState>,
    /// The one wait a model request gets; read back by the Agent loop pane's
    /// test, the way the web-search fields are.
    pub(crate) llm_timeout: Entity<InputState>,
    /// Sampling temperature; empty means the engine's own default.
    pub(crate) temperature: Entity<InputState>,
    /// Retries after the first attempt on a transient provider failure.
    pub(crate) retries: Entity<InputState>,
    shell_timeout: Entity<InputState>,
    /// The cap on completion tokens per turn; empty means no cap of our own.
    pub(crate) max_tokens: Entity<InputState>,
    /// The project's own verification command, empty when it has none.
    verify_command: Entity<InputState>,
    /// The local web-search endpoint (the Search API base).
    pub(crate) web_search_base: Entity<InputState>,
    /// Results one search asks for.
    pub(crate) web_search_results: Entity<InputState>,
    /// The API key being staged for the vault. Never read into the draft.
    web_search_key: Entity<InputState>,
    /// Decision provider fields edited from the Decision pane.
    decision_provider_id: Entity<InputState>,
    decision_url: Entity<InputState>,
    decision_api_key_env: Entity<InputState>,
    decision_model_id: Entity<InputState>,
    decision_model_version: Entity<InputState>,
    decision_timeout: Entity<InputState>,
    decision_preference: Entity<InputState>,
    decision_contracts: Entity<InputState>,
    decision_journal_capacity: Entity<InputState>,
    decision_journal_max_chars: Entity<InputState>,
    decision_router_deadline: Entity<InputState>,
    decision_router_attempts: Entity<InputState>,
    /// The interface font family; empty keeps the platform default.
    #[allow(dead_code)]
    ui_font_family: Entity<InputState>,
    /// The code font family; empty keeps the platform monospace default.
    #[allow(dead_code)]
    code_font_family: Entity<InputState>,
}

impl SettingsInputs {
    /// Build the fields.
    pub(crate) fn new(window: &mut Window, lang: Lang, cx: &mut Context<Shell>) -> Self {
        Self {
            system_prompt: cx.new(|cx| InputState::new(window, cx)),
            budget: cx.new(|cx| InputState::new(window, cx)),
            llm_timeout: cx.new(|cx| InputState::new(window, cx)),
            temperature: cx.new(|cx| InputState::new(window, cx)),
            retries: cx.new(|cx| InputState::new(window, cx)),
            shell_timeout: cx.new(|cx| InputState::new(window, cx)),
            max_tokens: cx.new(|cx| InputState::new(window, cx)),
            verify_command: cx.new(|cx| InputState::new(window, cx)),
            web_search_base: cx.new(|cx| InputState::new(window, cx)),
            web_search_results: cx.new(|cx| InputState::new(window, cx)),
            web_search_key: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(tr(lang, "settings.webSearchKeyPlaceholder"))
            }),
            decision_provider_id: cx.new(|cx| InputState::new(window, cx)),
            decision_url: cx.new(|cx| InputState::new(window, cx)),
            decision_api_key_env: cx.new(|cx| InputState::new(window, cx)),
            decision_model_id: cx.new(|cx| InputState::new(window, cx)),
            decision_model_version: cx.new(|cx| InputState::new(window, cx)),
            decision_timeout: cx.new(|cx| InputState::new(window, cx)),
            decision_preference: cx.new(|cx| InputState::new(window, cx)),
            decision_contracts: cx.new(|cx| InputState::new(window, cx)),
            decision_journal_capacity: cx.new(|cx| InputState::new(window, cx)),
            decision_journal_max_chars: cx.new(|cx| InputState::new(window, cx)),
            decision_router_deadline: cx.new(|cx| InputState::new(window, cx)),
            decision_router_attempts: cx.new(|cx| InputState::new(window, cx)),
            ui_font_family: cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(lang, "settings.uiFontPlaceholder"))
            }),
            code_font_family: cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(lang, "settings.codeFontPlaceholder"))
            }),
        }
    }

    /// Load the fields from the settings the dialog opened on.
    pub(crate) fn sync(&self, settings: &Settings, window: &mut Window, cx: &mut Context<Shell>) {
        let effective = settings.effective();
        set(&self.system_prompt, effective.system_prompt, window, cx);
        // The STORED budget, not the resolved one: the resolved value may be
        // auto-detected from the model, and echoing it here would persist it
        // into this workspace when any other field is saved.
        set(
            &self.budget,
            settings.workspace.agent.context_budget.to_string(),
            window,
            cx,
        );
        set(
            &self.llm_timeout,
            effective.llm_timeout_secs.to_string(),
            window,
            cx,
        );
        // The STORED value, not the resolved one: a blank field means "the
        // coding default", which is a different fact from 0.2 copied in.
        set(
            &self.temperature,
            settings
                .workspace
                .agent
                .temperature
                .map(|value| value.to_string())
                .unwrap_or_default(),
            window,
            cx,
        );
        set(
            &self.retries,
            effective.llm_max_retries.to_string(),
            window,
            cx,
        );
        set(
            &self.shell_timeout,
            effective.shell_timeout_secs.to_string(),
            window,
            cx,
        );
        set(
            &self.verify_command,
            settings
                .workspace
                .agent
                .verify_command
                .clone()
                .unwrap_or_default(),
            window,
            cx,
        );
        set(
            &self.max_tokens,
            settings
                .workspace
                .agent
                .max_tokens
                .map(|tokens| tokens.to_string())
                .unwrap_or_default(),
            window,
            cx,
        );
        set(
            &self.web_search_base,
            settings.global.web_search.base_url.clone(),
            window,
            cx,
        );
        set(
            &self.web_search_results,
            settings.global.web_search.results_per_search.to_string(),
            window,
            cx,
        );
        let decision = &settings.global.decision;
        set(
            &self.decision_provider_id,
            decision.provider_id.clone(),
            window,
            cx,
        );
        set(&self.decision_url, decision.url.clone(), window, cx);
        set(
            &self.decision_api_key_env,
            decision.api_key_env.clone(),
            window,
            cx,
        );
        set(
            &self.decision_model_id,
            decision.model_id.clone(),
            window,
            cx,
        );
        set(
            &self.decision_model_version,
            decision.model_version.clone(),
            window,
            cx,
        );
        set(
            &self.decision_timeout,
            decision.timeout_ms.to_string(),
            window,
            cx,
        );
        set(
            &self.decision_preference,
            decision.preference.join(", "),
            window,
            cx,
        );
        set(
            &self.decision_contracts,
            decision.enabled_contracts.join(", "),
            window,
            cx,
        );
        set(
            &self.decision_journal_capacity,
            decision.journal.capacity.to_string(),
            window,
            cx,
        );
        set(
            &self.decision_journal_max_chars,
            decision.journal.max_string_chars.to_string(),
            window,
            cx,
        );
        set(
            &self.decision_router_deadline,
            decision.router.default_deadline_ms.to_string(),
            window,
            cx,
        );
        set(
            &self.decision_router_attempts,
            decision.router.max_attempts.to_string(),
            window,
            cx,
        );
        set(
            &self.ui_font_family,
            settings.global.general.ui_font_family.clone(),
            window,
            cx,
        );
        set(
            &self.code_font_family,
            settings.global.general.code_font_family.clone(),
            window,
            cx,
        );
    }

    /// Write the fields back into the draft.
    pub(crate) fn read(&self, settings: &mut Settings, cx: &App) -> Vec<&'static str> {
        let mut refused = Vec::new();
        settings.workspace.agent.system_prompt = self.system_prompt.read(cx).value().to_string();
        let budget = self.budget.read(cx).value().trim().to_string();
        if let Some(parsed) = parse_capacity(&budget) {
            settings.workspace.agent.context_budget = parsed;
        }
        let verify = self.verify_command.read(cx).value().trim().to_string();
        settings.workspace.agent.verify_command = (!verify.is_empty()).then_some(verify);
        let llm_timeout = self.llm_timeout.read(cx).value().trim().to_string();
        if let Ok(parsed) = llm_timeout.parse::<u64>() {
            settings.workspace.agent.llm_timeout_secs = parsed.max(1);
        }
        let temperature = self.temperature.read(cx).value().trim().to_string();
        if temperature.is_empty() {
            settings.workspace.agent.temperature = None;
        } else {
            match temperature.parse::<f32>() {
                Ok(parsed) if parsed.is_finite() && (0.0..=2.0).contains(&parsed) => {
                    settings.workspace.agent.temperature = Some(parsed);
                }
                _ => refused.push("settings.temperatureInvalid"),
            }
        }
        let retries = self.retries.read(cx).value().trim().to_string();
        if let Ok(parsed) = retries.parse::<u32>() {
            // A ten-retry budget is already generous; more is a hang dressed
            // up as resilience.
            settings.workspace.agent.llm_max_retries = parsed.min(10);
        }
        let timeout = self.shell_timeout.read(cx).value().trim().to_string();
        if let Ok(parsed) = timeout.parse::<u64>() {
            settings.workspace.agent.shell_timeout_secs = parsed.max(1);
        }
        let tokens = self.max_tokens.read(cx).value().trim().to_string();
        if tokens.is_empty() {
            settings.workspace.agent.max_tokens = None;
        } else {
            match parse_capacity(&tokens) {
                Some(0) => settings.workspace.agent.max_tokens = None,
                Some(parsed) if parsed <= u32::MAX as usize => {
                    settings.workspace.agent.max_tokens = Some(parsed as u32);
                }
                // A count too large for the wire is as unreadable as a word:
                // clamping it would send a value the reader never typed.
                _ => refused.push("settings.maxOutputTokensInvalid"),
            }
        }
        let base = self.web_search_base.read(cx).value().trim().to_string();
        settings.global.web_search.base_url = if base.is_empty() {
            crate::web::DEFAULT_BASE_URL.to_string()
        } else {
            base
        };
        let results = self.web_search_results.read(cx).value().trim().to_string();
        if let Ok(parsed) = results.parse::<usize>() {
            settings.global.web_search.results_per_search =
                parsed.clamp(1, crate::web::MAX_RESULTS);
        }
        let decision = &mut settings.global.decision;
        decision.provider_id = self
            .decision_provider_id
            .read(cx)
            .value()
            .trim()
            .to_string();
        decision.url = self.decision_url.read(cx).value().trim().to_string();
        if matches!(decision.provider_kind.trim(), "nemotron" | "systemone") {
            if decision.url.is_empty() {
                decision.url = "https://integrate.api.nvidia.com/v1/systemone".to_string();
            }
            if decision.model_id.trim().is_empty() {
                decision.model_id = "nvidia/nemotron-3.5-decision-8b".to_string();
            }
        }
        decision.api_key_env = self
            .decision_api_key_env
            .read(cx)
            .value()
            .trim()
            .to_string();
        decision.model_id = self.decision_model_id.read(cx).value().trim().to_string();
        decision.model_version = self
            .decision_model_version
            .read(cx)
            .value()
            .trim()
            .to_string();
        let timeout = self.decision_timeout.read(cx).value().trim().to_string();
        if timeout.is_empty() {
            decision.timeout_ms = 5_000;
        } else {
            match timeout.parse::<u64>() {
                Ok(parsed) if parsed > 0 => decision.timeout_ms = parsed,
                _ => refused.push("settings.decisionTimeoutInvalid"),
            }
        }
        let split_list = |text: String| -> Vec<String> {
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect()
        };
        decision.preference = split_list(self.decision_preference.read(cx).value().to_string());
        decision.enabled_contracts =
            split_list(self.decision_contracts.read(cx).value().to_string());
        let capacity = self
            .decision_journal_capacity
            .read(cx)
            .value()
            .trim()
            .to_string();
        if capacity.is_empty() {
            decision.journal.capacity = 512;
        } else {
            match capacity.parse::<usize>() {
                Ok(parsed) if parsed > 0 => decision.journal.capacity = parsed,
                _ => refused.push("settings.decisionJournalCapacityInvalid"),
            }
        }
        let max_chars = self
            .decision_journal_max_chars
            .read(cx)
            .value()
            .trim()
            .to_string();
        if max_chars.is_empty() {
            decision.journal.max_string_chars = 256;
        } else {
            match max_chars.parse::<usize>() {
                Ok(parsed) if parsed > 0 => decision.journal.max_string_chars = parsed,
                _ => refused.push("settings.decisionJournalMaxCharsInvalid"),
            }
        }
        let deadline = self
            .decision_router_deadline
            .read(cx)
            .value()
            .trim()
            .to_string();
        if deadline.is_empty() {
            decision.router.default_deadline_ms = 10_000;
        } else {
            match deadline.parse::<u64>() {
                Ok(parsed) if parsed > 0 => decision.router.default_deadline_ms = parsed,
                _ => refused.push("settings.decisionRouterDeadlineInvalid"),
            }
        }
        let attempts = self
            .decision_router_attempts
            .read(cx)
            .value()
            .trim()
            .to_string();
        if attempts.is_empty() {
            decision.router.max_attempts = 1;
        } else {
            match attempts.parse::<usize>() {
                Ok(parsed) => decision.router.max_attempts = parsed,
                Err(_) => refused.push("settings.decisionRouterAttemptsInvalid"),
            }
        }
        // The font-family pickers write the draft directly; there is no text
        // field left to read back here.
        refused
    }
}

/// The Vault pane's text fields.
pub(crate) struct VaultInputs {
    /// The admin passphrase, masked.
    pub(crate) passphrase: Entity<InputState>,
    /// The second copy a create asks for, masked.
    pub(crate) confirm: Entity<InputState>,
    /// The name of the entry being added.
    pub(crate) name: Entity<InputState>,
    /// The value of the entry being added, masked.
    pub(crate) value: Entity<InputState>,
}

impl VaultInputs {
    /// Build the fields, with the pane's own placeholders.
    pub(crate) fn new(window: &mut Window, lang: Lang, cx: &mut Context<Shell>) -> Self {
        let passphrase = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(tr(lang, "settings.vaultPassphrasePlaceholder"))
        });
        let confirm = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(tr(lang, "settings.vaultConfirmPlaceholder"))
        });
        let name = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr(lang, "settings.vaultNamePlaceholder"))
        });
        let value = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(tr(lang, "settings.vaultValuePlaceholder"))
        });
        Self {
            passphrase,
            confirm,
            name,
            value,
        }
    }
}

/// The name a provider is shown under: the name the tree carries, else the
/// shipped family's own name, else its id.
pub(crate) fn provider_label(id: &str, name: Option<&str>) -> String {
    if let Some(named) = name.map(str::trim).filter(|named| !named.is_empty()) {
        return named.to_string();
    }
    crate::settings::global::built_in(id)
        .map(|(label, _, _)| label.to_string())
        .unwrap_or_else(|| id.to_string())
}

/// The default-model control's text: the chosen model, or the no-default word.
fn default_model_label(settings: &crate::settings::Settings, lang: Lang) -> String {
    match &settings.global.default_model {
        Some(reference) => format!(
            "{} · {}",
            provider_display(settings, &reference.provider),
            settings.model_display_name(reference)
        ),
        None => lang.tr("settings.defaultModelNone").to_string(),
    }
}

/// One provider's group in the default-model menu.
struct DefaultModelGroup {
    /// The provider heading, already resolved to its display name.
    heading: String,
    /// One row per model: the label, the reference it selects, and whether it
    /// is the default in force.
    rows: Vec<(String, crate::settings::global::ModelRef, bool)>,
}

/// The provider groups one query leaves, labels already resolved.
fn default_model_matches(
    settings: &crate::settings::Settings,
    query: &str,
    active: &str,
) -> Vec<DefaultModelGroup> {
    let needle = query.trim().to_lowercase();
    settings
        .catalogs_by_provider(active)
        .into_iter()
        .filter_map(|(provider, models)| {
            let heading = provider_display(settings, &provider);
            let rows: Vec<(String, crate::settings::global::ModelRef, bool)> = models
                .into_iter()
                .filter_map(|nickname| {
                    let reference = crate::settings::global::ModelRef {
                        provider: provider.clone(),
                        model: nickname,
                    };
                    let label =
                        format!("{} · {}", heading, settings.model_display_name(&reference));
                    if !needle.is_empty() && !label.to_lowercase().contains(&needle) {
                        return None;
                    }
                    let checked = settings.global.default_model.as_ref() == Some(&reference);
                    Some((label, reference, checked))
                })
                .collect();
            (!rows.is_empty()).then_some(DefaultModelGroup { heading, rows })
        })
        .collect()
}

/// The provider's display name as the models UI shows it: the reader's name
/// for it, else the shipped label, else the id.
fn provider_display(settings: &crate::settings::Settings, id: &str) -> String {
    let name = settings
        .global
        .providers
        .get(id)
        .and_then(|provider| provider.name.as_deref())
        .or_else(|| {
            settings
                .global
                .plugin_providers
                .get(id)
                .and_then(|provider| provider.name.as_deref())
        });
    provider_label(id, name)
}

/// The label of the provider's API-key source control.
pub(crate) fn vault_source_label(lang: Lang, entry: Option<&str>) -> String {
    match entry.map(str::trim).filter(|entry| !entry.is_empty()) {
        Some(entry) => tr_args(lang, "settings.vaultSource", &[("name", entry.to_string())]),
        None => tr(lang, "settings.vaultChoose"),
    }
}

/// Load a provider into the open editor: the tree carries the values, and the
/// text engines are what the reader sees.
pub(crate) fn load_provider_into_form(
    shell: &mut Shell,
    id: &str,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let Some(provider) = shell.state.draft().global.providers.get(id).cloned() else {
        return;
    };
    let label = provider_label(id, provider.name.as_deref());
    set_value(&shell.add_route, id.to_string(), window, cx);
    set_value(&shell.add_display, label, window, cx);
    set_value(&shell.add_base_url, provider.base_url.clone(), window, cx);
    // One editor per leaf, so the reference's per-row inputs are per-row
    // engines rather than one shared field that collapses every row into one.
    let lang = shell.state.lang;
    let id_hint = crate::i18n::tr(lang, "settings.modelId");
    let name_hint = crate::i18n::tr(lang, "settings.providerDisplayName");
    let context_hint = crate::i18n::tr(lang, "settings.models.contextWindowPlaceholder");
    let threshold_hint = crate::i18n::tr(lang, "settings.models.autoCompactThresholdPlaceholder");
    shell.model_rows = provider
        .models
        .iter()
        .map(|(key, entry)| ModelRowEditor {
            key: key.clone(),
            entry: entry.clone(),
            id: cx.new(|cx| {
                let mut state = InputState::new(window, cx).placeholder(id_hint.clone());
                state.set_value(entry.model.clone(), window, cx);
                state
            }),
            name: cx.new(|cx| {
                let mut state = InputState::new(window, cx).placeholder(name_hint.clone());
                state.set_value(entry.name.clone().unwrap_or_default(), window, cx);
                state
            }),
            context_window: cx.new(|cx| {
                let mut state = InputState::new(window, cx)
                    .placeholder(context_hint.clone())
                    .validate(digits_only);
                state.set_value(
                    entry
                        .context_window
                        .map(|value| value.to_string())
                        .unwrap_or_default(),
                    window,
                    cx,
                );
                state
            }),
            auto_compact_threshold: cx.new(|cx| {
                let mut state = InputState::new(window, cx)
                    .placeholder(threshold_hint.clone())
                    .validate(digits_only);
                state.set_value(
                    entry
                        .auto_compact_threshold
                        .map(|value| value.to_string())
                        .unwrap_or_default(),
                    window,
                    cx,
                );
                state
            }),
            open: false,
        })
        .collect();
    shell.watch_model_rows(window, cx);
    set_value(&shell.new_model_id, String::new(), window, cx);
    set_value(&shell.new_model_name, String::new(), window, cx);
    shell.catalogue_choice = None;
    shell.catalogue_open = false;
    shell.state.begin_provider_edit(id);
}

/// Replace one text engine's value, without firing a change event.
fn set_value(
    input: &Entity<InputState>,
    value: String,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    input.update(cx, |state, cx| state.set_value(value, window, cx));
}

/// The model capacity fields take a plain count of tokens: a letter is refused
/// as it is typed or pasted, not only when the form saves.
fn digits_only(text: &str, _cx: &mut App) -> bool {
    text.chars().all(|character| character.is_ascii_digit())
}

/// Replace a multiline editor's value.
fn set_textarea_value(
    input: &Entity<TextareaState>,
    value: String,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    input.update(cx, |state, cx| state.set_value(value, window, cx));
}
/// The alias the pane uses for a text engine replacement.
fn set(input: &Entity<InputState>, value: String, window: &mut Window, cx: &mut Context<Shell>) {
    set_value(input, value, window, cx);
}

/// Switch the interface language.
fn language_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    let lang = if key == "zh" { Lang::Zh } else { Lang::En };
    shell.state.lang = lang;
    shell.state.draft_mut().global.general.lang = lang.locale().to_string();
    cx.notify();
}

/// Switch the colour mode and remember it.
///
/// An extension theme carries its own mode and would otherwise re-apply itself
/// on every sync, so an explicit appearance pick drops the palette override
/// and shows the kit theme for the chosen mode.
fn theme_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    shell.state.draft_mut().global.general.theme_mode = key.to_string();
    shell.state.draft_mut().global.general.extension_theme = None;
    crate::theme::clear_extension_tokens();
    crate::theme::apply_here(key, cx);
    cx.notify();
}

/// Step the conversation font size and remember it.
fn font_size_action(shell: &mut Shell, delta: i32, cx: &mut Context<Shell>) {
    let current = shell.state.draft().global.general.content_font_size as i32;
    let next = (current + delta).clamp(
        crate::theme::CONTENT_MIN as i32,
        crate::theme::CONTENT_MAX as i32,
    ) as u32;
    if next == shell.state.draft().global.general.content_font_size {
        return;
    }
    shell.state.draft_mut().global.general.content_font_size = next;
    cx.notify();
}

/// Step the sidebar font size and remember it.
fn sidebar_font_size_action(shell: &mut Shell, delta: i32, cx: &mut Context<Shell>) {
    let configured = shell.state.draft().global.general.sidebar_font_size;
    let current = crate::theme::sidebar_font_size(configured) as i32;
    let next = (current + delta).clamp(
        crate::theme::SIDEBAR_FONT_MIN as i32,
        crate::theme::SIDEBAR_FONT_MAX as i32,
    ) as u32;
    if next == current as u32 {
        return;
    }
    shell.state.draft_mut().global.general.sidebar_font_size =
        (next != crate::theme::SIDEBAR_FONT_DEFAULT).then_some(next);
    cx.notify();
}

/// Pick the interface font family; the empty string is the system default.
pub(crate) fn ui_font_action(shell: &mut Shell, family: &str, cx: &mut Context<Shell>) {
    shell.state.draft_mut().global.general.ui_font_family = family.to_string();
    cx.notify();
}

/// Pick the code font family; the empty string is the platform monospace.
pub(crate) fn code_font_action(shell: &mut Shell, family: &str, cx: &mut Context<Shell>) {
    shell.state.draft_mut().global.general.code_font_family = family.to_string();
    cx.notify();
}

/// One option of the General permission select: the label and the same
/// one-line consequence the composer menu shows.
fn permission_option_text(
    lang: Lang,
    permission: &str,
    sandbox_on: bool,
    network: &super::permission::NetworkFacts<'_>,
) -> String {
    let mode = super::permission::Mode::from_permission(permission);
    let release = if sandbox_on {
        super::permission::ShellRelease::None
    } else {
        super::permission::ShellRelease::Settings
    };
    format!(
        "{} · {}",
        mode.label(lang),
        mode.consequence(lang, false, release, network)
    )
}

/// Choose the default permission mode for new sessions.
pub(crate) fn permission_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    shell.request_permission(key, cx);
}

/// The ONE sentence a widening preset gate draws.
pub(crate) fn widening_sentence(
    lang: Lang,
    name: &str,
    previous: &str,
    facts: &[crate::preset_catalogue::RiskFact],
) -> String {
    let clauses: Vec<String> = facts.iter().map(|fact| fact_clause(lang, *fact)).collect();
    tr_args(
        lang,
        "settings.presetRiskDescription",
        &[
            ("name", name.to_string()),
            ("previous", previous.to_string()),
            ("facts", clauses.join(clause_separator(lang))),
        ],
    )
}

/// The sentence the master preset switch draws before it turns everything off.
pub(crate) fn presets_off_sentence(
    lang: Lang,
    facts: &[crate::preset_catalogue::RiskFact],
) -> String {
    let clauses: Vec<String> = facts.iter().map(|fact| fact_clause(lang, *fact)).collect();
    tr_args(
        lang,
        "settings.presetsOffDescription",
        &[("facts", clauses.join(clause_separator(lang)))],
    )
}

/// The sentence the master SANDBOX switch draws before it turns heel off.
pub(crate) fn sandbox_off_sentence(
    lang: Lang,
    facts: &[crate::preset_catalogue::RiskFact],
) -> String {
    let clauses: Vec<String> = facts.iter().map(|fact| fact_clause(lang, *fact)).collect();
    tr_args(
        lang,
        "settings.sandboxOffDescription",
        &[("facts", clauses.join(clause_separator(lang)))],
    )
}

/// The Use-in-this-chat label, and whether that action is available at all.
pub(crate) fn preset_use_action(
    lang: Lang,
    in_chat: bool,
    blocked: bool,
    sandbox_widens: bool,
    presets_on: bool,
) -> (String, bool) {
    if !presets_on {
        return (tr(lang, "settings.presetsOffAction"), false);
    }
    if sandbox_widens {
        return (tr(lang, "settings.presetSandboxWidensAction"), false);
    }
    if blocked {
        return (tr(lang, "settings.presetTrustToUse"), false);
    }
    if in_chat {
        return (tr(lang, "settings.presetInUse"), false);
    }
    (tr(lang, "settings.presetUseInChat"), true)
}

/// How the clauses of one confirmation sentence are joined.
fn clause_separator(lang: Lang) -> &'static str {
    if lang == Lang::Zh { "；" } else { "; " }
}

/// One consequence, in the reader's words.
fn fact_clause(lang: Lang, fact: crate::preset_catalogue::RiskFact) -> String {
    use crate::preset_catalogue::RiskFact;
    match fact {
        RiskFact::FullAccess => tr(lang, "settings.presetRiskFullAccess"),
        RiskFact::SandboxOff => tr_args(
            lang,
            "settings.presetRiskSandboxOff",
            &[(
                "reason",
                agent::tools::bash::PRESET_SANDBOX_OFF_REASON.to_string(),
            )],
        ),
        RiskFact::EgressDeniedAll => tr(lang, "settings.presetRiskEgressDenied"),
        RiskFact::AdvisoryPolicy => tr(lang, "settings.presetRiskAdvisory"),
        RiskFact::LosesPermissionCeiling => tr(lang, "settings.presetsOffPermissionCeiling"),
        RiskFact::LosesPathScope => tr(lang, "settings.presetsOffPathScope"),
        RiskFact::LosesSandbox => tr(lang, "settings.presetsOffSandbox"),
        RiskFact::LosesEgress => tr(lang, "settings.presetsOffEgress"),
        RiskFact::LosesToolSet => tr(lang, "settings.presetsOffToolSet"),
        RiskFact::LosesPolicyModules => tr(lang, "settings.presetsOffPolicyModules"),
        RiskFact::SandboxOffFilesystem => tr(lang, "settings.sandboxOffFilesystem"),
        RiskFact::SandboxOffEgress => tr(lang, "settings.sandboxOffEgress"),
        RiskFact::SandboxOffOverridesPresets => tr(lang, "settings.sandboxOffOverridesPresets"),
    }
}

/// Write one of the General pane's string preferences.
fn preference_action(
    shell: &mut Shell,
    field: fn(&mut crate::settings::Settings) -> &mut String,
    value: &str,
    cx: &mut Context<Shell>,
) {
    let draft = shell.state.draft_mut();
    if field(draft) == value {
        return;
    }
    *field(draft) = value.to_string();
    cx.notify();
}

/// Show or hide the coding view, and save it at once.
fn developer_tools_action(shell: &mut Shell, on: bool, cx: &mut Context<Shell>) {
    shell.state.draft_mut().global.general.developer_tools = on;
    shell.developer_tools_failed = false;
    cx.notify();
}

/// Flip the master preset switch from the Agent presets pane.
fn presets_enabled_action(shell: &mut Shell, on: bool, cx: &mut Context<Shell>) {
    shell.request_presets_enabled(on, cx);
}

/// Flip the master SANDBOX switch from the Agent presets pane.
fn sandbox_enabled_action(shell: &mut Shell, on: bool, cx: &mut Context<Shell>) {
    shell.request_sandbox_enabled(on, cx);
}

/// Offer or withdraw the web-search tool.
fn web_tools_action(shell: &mut Shell, on: bool, cx: &mut Context<Shell>) {
    shell.state.draft_mut().workspace.agent.web_tools_enabled = on;
    cx.notify();
}

/// Which HTTP verb the local search request is sent with.
fn web_search_method_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    shell.state.draft_mut().global.web_search.method = key.to_string();
    cx.notify();
}

/// Turn Decision Intelligence on or off.
fn decision_enabled_action(shell: &mut Shell, on: bool, cx: &mut Context<Shell>) {
    shell.state.draft_mut().global.decision.enabled = on;
    cx.notify();
}

/// Choose the Decision adoption mode.
fn decision_mode_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    if matches!(key, "shadow" | "flagged") {
        shell.state.draft_mut().global.decision.mode = key.to_string();
        cx.notify();
    }
}

/// Choose the Decision provider adapter kind.
fn decision_provider_kind_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    shell.state.draft_mut().global.decision.provider_kind = key.to_string();
    cx.notify();
}

/// Whether the Decision journal records redacted inputs or only digests.
fn decision_journal_inputs_action(shell: &mut Shell, on: bool, cx: &mut Context<Shell>) {
    shell
        .state
        .draft_mut()
        .global
        .decision
        .journal
        .include_inputs = on;
    cx.notify();
}

/// The document that owns the persona in force, as the persona row names it.
pub(crate) fn persona_owner_label(
    effective: &crate::settings::Effective,
    global: &crate::settings::global::GlobalSettings,
    lang: crate::i18n::Lang,
) -> String {
    if effective.preset_system_prompt.is_some() && !effective.preset_id.is_empty() {
        let name = global
            .preset(&effective.preset_id)
            .and_then(|preset| preset.name.clone())
            .unwrap_or_else(|| effective.preset_id.clone());
        return crate::i18n::tr_args(lang, "settings.personaOwnerPreset", &[("preset", name)]);
    }
    crate::i18n::tr(lang, "settings.personaOwnerWorkspace").to_string()
}

/// Attach or detach the memory store.
fn memory_action(shell: &mut Shell, on: bool, cx: &mut Context<Shell>) {
    shell.state.draft_mut().workspace.agent.memory_enabled = on;
    cx.notify();
}

/// Turn governed knowledge capture on or off.
fn memory_capture_action(shell: &mut Shell, on: bool, cx: &mut Context<Shell>) {
    if !shell.state.draft().workspace.agent.memory_enabled {
        let notice = tr(shell.state.lang, "settings.memoryCaptureNeedsMemory").to_string();
        shell.state.notice(notice);
        cx.notify();
        return;
    }
    shell.state.draft_mut().workspace.agent.memory_capture = on;
    cx.notify();
}

/// Choose the generation-policy round's mode (issue #466).
pub(crate) fn generation_policy_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    let Some(mode) = crate::settings::workspace::generation_policy_mode(key) else {
        return;
    };
    preference_action(
        shell,
        |settings| &mut settings.workspace.agent.generation_policy,
        mode.as_str(),
        cx,
    );
}

/// How much of a tool call the transcript shows.
fn transcript_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    preference_action(
        shell,
        |settings| &mut settings.global.general.transcript_view,
        key,
        cx,
    );
}

/// Where a link in the transcript opens.
fn link_opening_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    preference_action(
        shell,
        |settings| &mut settings.global.general.link_opening,
        key,
        cx,
    );
}

/// What Enter does while a turn streams.
fn composer_enter_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    preference_action(
        shell,
        |settings| &mut settings.global.general.composer_enter,
        key,
        cx,
    );
}

/// How much performance and usage detail the footer shows.
fn performance_usage_action(shell: &mut Shell, key: &str, cx: &mut Context<Shell>) {
    preference_action(
        shell,
        |settings| &mut settings.global.general.performance_usage,
        key,
        cx,
    );
}

/// The one reveal path the account pane's button and the header action share.
pub(crate) fn reveal_config_shared(shell: &mut Shell, cx: &mut Context<Shell>) {
    let lang = shell.state.lang;
    match crate::settings::reveal_config() {
        Ok(()) => {
            shell.config_open_failed = false;
            shell
                .state
                .notice(tr(lang, "settings.openedConfig").to_string());
        }
        Err(error) => {
            shell.config_open_failed = true;
            shell
                .state
                .notice(format!("{} {error}", tr(lang, "settings.revealFailed")));
        }
    }
    cx.notify();
}

/// The editable fields whose shipped default the dialog can restore.
#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum Field {
    /// The LLM request timeout, which bounds one model call at the engine and
    /// on the wire.
    LlmTimeout,
    /// The sampling temperature for every request.
    Temperature,
    /// The retry budget for a transient provider failure.
    Retries,
    /// The shell command timeout.
    ShellTimeout,
    /// The context budget.
    Budget,
    /// The cap on completion tokens per turn.
    MaxTokens,
    /// The project's own verification command.
    VerifyCommand,
    /// The local web-search endpoint.
    WebSearchBase,
    /// Results one search asks for.
    WebSearchResults,
    /// The interface font family.
    UiFont,
    /// The code font family.
    CodeFont,
    /// Decision provider fields.
    DecisionProviderId,
    DecisionUrl,
    DecisionApiKeyEnv,
    DecisionModelId,
    DecisionModelVersion,
    DecisionTimeout,
    DecisionPreference,
    DecisionContracts,
    DecisionJournalCapacity,
    DecisionJournalMaxChars,
    DecisionRouterDeadline,
    DecisionRouterAttempts,
}

impl Field {
    /// The shipped default for this field, as the text its input holds.
    fn default_text(self) -> String {
        let default = Settings::default();
        match self {
            Field::LlmTimeout => default.workspace.agent.llm_timeout_secs.to_string(),
            Field::Temperature => default
                .workspace
                .agent
                .temperature
                .map(|value| value.to_string())
                .unwrap_or_default(),
            Field::Retries => default.workspace.agent.llm_max_retries.to_string(),
            Field::ShellTimeout => default.workspace.agent.shell_timeout_secs.to_string(),
            Field::Budget => default.workspace.agent.context_budget.to_string(),
            Field::MaxTokens => default
                .workspace
                .agent
                .max_tokens
                .map(|tokens| tokens.to_string())
                .unwrap_or_default(),
            Field::VerifyCommand => default.workspace.agent.verify_command.unwrap_or_default(),
            Field::WebSearchBase => default.global.web_search.base_url.clone(),
            Field::WebSearchResults => default.global.web_search.results_per_search.to_string(),
            Field::UiFont => default.global.general.ui_font_family.clone(),
            Field::CodeFont => default.global.general.code_font_family.clone(),
            Field::DecisionProviderId => default.global.decision.provider_id.clone(),
            Field::DecisionUrl => default.global.decision.url.clone(),
            Field::DecisionApiKeyEnv => default.global.decision.api_key_env.clone(),
            Field::DecisionModelId => default.global.decision.model_id.clone(),
            Field::DecisionModelVersion => default.global.decision.model_version.clone(),
            Field::DecisionTimeout => default.global.decision.timeout_ms.to_string(),
            Field::DecisionPreference => default.global.decision.preference.join(", "),
            Field::DecisionContracts => default.global.decision.enabled_contracts.join(", "),
            Field::DecisionJournalCapacity => default.global.decision.journal.capacity.to_string(),
            Field::DecisionJournalMaxChars => {
                default.global.decision.journal.max_string_chars.to_string()
            }
            Field::DecisionRouterDeadline => default
                .global
                .decision
                .router
                .default_deadline_ms
                .to_string(),
            Field::DecisionRouterAttempts => {
                default.global.decision.router.max_attempts.to_string()
            }
        }
    }
}

/// One button of the permission risk gate.
struct GateButton {
    /// The control id, stable for the click tests.
    id: &'static str,
    /// The button's own label, already localized.
    label: SharedString,
    /// Whether this is the filled confirm rather than the outline cancel.
    primary: bool,
    /// The measured minimum width for this position.
    min_w: f32,
    /// Whether the reference's acknowledgement has released the button.
    enabled: bool,
    /// The write the press performs.
    action: fn(&mut Shell, &mut Context<Shell>),
}

/// Which of the Skills pane's two disclosure controls a press flips.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SkillsControl {
    /// The browse-all list over every discovered skill.
    Browse,
    /// The executor-dirs list over the sources themselves.
    Dirs,
}

/// Which focused skills write a switch performs when it flips.
#[derive(Clone)]
enum SkillWrite {
    /// The workspace's per-skill off list.
    Disabled,
    /// One executor directory's own enabled flag.
    Source(String),
}

/// Which skills the browse-all list shows: All, the enabled ones, or the
/// switched-off ones.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum SkillFilter {
    /// Every discovered skill, on or off.
    #[default]
    All,
    /// Only the skills a build would register.
    Enabled,
    /// Only the switched-off ones, so they can be switched back on.
    Disabled,
}

impl SkillFilter {
    /// Whether a skill with this enabled flag belongs under this filter.
    pub(crate) fn matches(self, enabled: bool) -> bool {
        match self {
            Self::All => true,
            Self::Enabled => enabled,
            Self::Disabled => !enabled,
        }
    }

    /// The label the segment draws.
    pub(crate) fn label_key(self) -> &'static str {
        match self {
            Self::All => "settings.skillsFilterAll",
            Self::Enabled => "settings.pluginEnabled",
            Self::Disabled => "settings.pluginDisabled",
        }
    }

    /// The debug selector stem the segment and its count carry.
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::All => "skills-filter-all",
            Self::Enabled => "skills-filter-enabled",
            Self::Disabled => "skills-filter-disabled",
        }
    }
}

/// Whether a skill survives the search field: its name or its source.
fn skill_matches(query: &str, skill: &DiscoveredSkill) -> bool {
    query.is_empty()
        || crate::state::matches(query, &skill.name)
        || crate::state::matches(query, &skill.source)
}

/// The browse rows: the search AND the state filter, in catalogue order.
pub(crate) fn browse_skills<'a>(
    skills: &'a [DiscoveredSkill],
    query: &str,
    filter: SkillFilter,
) -> Vec<&'a DiscoveredSkill> {
    skills
        .iter()
        .filter(|skill| filter.matches(skill.enabled) && skill_matches(query, skill))
        .collect()
}

/// The three counts the filter shows, in All / Enabled / Disabled order.
pub(crate) fn skill_filter_counts(skills: &[DiscoveredSkill], query: &str) -> [usize; 3] {
    let mut counts = [0usize; 3];
    for skill in skills.iter().filter(|skill| skill_matches(query, skill)) {
        counts[0] += 1;
        counts[if skill.enabled { 1 } else { 2 }] += 1;
    }
    counts
}

/// The tint a source card's initial is drawn in, derived from the source name.
fn source_tint(name: &str) -> u32 {
    const TINTS: [u32; 6] = [
        0x4176E6, // the accent blue
        0x2E9E6B, // green
        0xB8791E, // amber
        0x8B5CF6, // violet
        0xD9534F, // red
        0x2F7D8C, // teal
    ];
    let sum: usize = name.bytes().map(|byte| byte as usize).sum();
    TINTS[sum % TINTS.len()]
}

/// One option of a [`SelectRow`]: the value the setting stores and the label
/// the reference shows for it.
type RowOption = (&'static str, String);

/// Everything one General-pane select row needs: the control's own id and its
/// two copy keys, the current value, the offered options and the write a pick
/// performs.
struct SelectRow {
    /// The control id, stable for the click tests.
    id: &'static str,
    /// The row's title key.
    title: &'static str,
    /// The row's description key, which the reference's LanguageRow alone
    /// omits.
    desc: Option<&'static str>,
    /// The value the setting currently holds.
    current: String,
    /// The offered values and their labels, in the reference's own order.
    options: Vec<RowOption>,
    /// The write a pick performs.
    action: fn(&mut Shell, &str, &mut Context<Shell>),
}

/// Everything one General-pane font-size stepper row needs: its copy keys and
/// ids, the value it edits, the range it walks and the write a step performs.
#[derive(Clone, Copy)]
struct FontSizeRow {
    /// The row's title key.
    label: &'static str,
    /// The row's description key.
    hint: &'static str,
    /// The stepper's own id, which owns the hover group.
    stepper_id: &'static str,
    /// The up chevron's id.
    increase_id: &'static str,
    /// The down chevron's id.
    decrease_id: &'static str,
    /// The value the setting currently holds.
    value: u32,
    /// The low end of the stepper's range.
    min: u32,
    /// The high end of the stepper's range.
    max: u32,
    /// The write a step performs.
    action: fn(&mut Shell, i32, &mut Context<Shell>),
}

/// Everything one General-pane font-family picker needs: its copy keys and
/// id, the chosen family, the installed families it offers and the write a
/// pick performs.
struct FontFamilyRow<'a> {
    /// The control id, stable for the click tests.
    id: &'static str,
    /// The row's title key.
    label: &'static str,
    /// The row's description key.
    hint: &'static str,
    /// The default option's label key.
    placeholder: &'static str,
    /// The family the setting currently holds; empty means the default.
    current: String,
    /// The installed families on offer, already sorted.
    fonts: &'a [String],
    /// The write a pick performs.
    action: fn(&mut Shell, &str, &mut Context<Shell>),
}

/// The package whose trust confirmation is open.
#[derive(Clone)]
pub(crate) struct TrustConfirm {
    /// The settings id, which the confirm handler trusts.
    pub(crate) id: String,
    /// The row title the reader pressed.
    pub(crate) title: String,
    /// The source label, or an em dash when the record knew none.
    pub(crate) source: String,
    /// What the package declares, in the only shape the dialog may draw.
    pub(crate) launches: Vec<crate::mcp::McpLaunch>,
}

/// The content of one 56px plugin list row.
struct PluginListRow {
    /// The stable debug selector and element id.
    selector: String,
    /// The 24px tinted leading square.
    icon: AnyElement,
    /// The 14px/500 title.
    title: String,
    /// An optional pill after the title (Problem, Experimental).
    title_pill: Option<AnyElement>,
    /// The 12px tertiary one-line description.
    description: String,
    /// The version/source suffix on the description line.
    meta: String,
    /// The ink that suffix takes. Status words (Connected, Failed) keep their
    /// meaning colour; ordinary metadata uses the faint tone.
    meta_ink: u32,
    /// The far-right control (a toggle, or nothing).
    trailing: AnyElement,
}

/// One preset card's data, gathered before the card builder borrows the context.
struct PresetCardData {
    id: String,
    display: String,
    description: String,
    plugins: Vec<String>,
    builtin: bool,
    /// The authorization level in force (declared, or derived).
    level: u8,
    /// The session's requested mode, the other half of the cap the card names.
    session_permission: String,
    /// The RESOLVED scope: the intersection of the declaration with the
    /// session tier and the workspace's egress state.
    resolved: crate::preset_catalogue::ResolvedPresetScope,
    permission: Option<String>,
    sandbox: Option<crate::settings::global::SandboxChoice>,
    sandbox_widens: bool,
    /// Whether the settings master switch applies heel. Off does not switch
    /// the PRESET off - every other field still applies - but it overrides the
    /// card heel arm declared in the preset, and the card says so.
    sandbox_on: bool,
    egress: Option<Vec<String>>,
    parallel_tool_calls: Option<bool>,
    mcp_tools: Option<Vec<String>>,
    builtin_policy: Vec<String>,
    policy_mode: crate::settings::global::PolicyMode,
    blocked: bool,
    tools: Option<Vec<String>>,
    skills: Option<Vec<String>>,
    mcps: Option<Vec<String>>,
    extensions: Option<Vec<String>>,
    system_prompt: Option<String>,
    has_policy: bool,
    trusted: bool,
    is_default: bool,
    in_chat: bool,
    has_chat: bool,
    /// Whether the master switch lets presets apply. When it is off the card is
    /// dimmed and its selection actions are refused with a reason, while its
    /// details, trust and editor stay usable (the FILES still load).
    presets_on: bool,
    details_open: bool,
    /// Whether the card's Advanced block is open. Mode details starts with it
    /// collapsed, so the card leads with the one mode decision.
    advanced_open: bool,
    slot: String,
}

/// The stable selectors and switch state one master row owns.
struct MasterRow {
    row_selector: &'static str,
    title_selector: &'static str,
    consequence_selector: &'static str,
    switch_id: &'static str,
    on: bool,
}

impl Shell {
    /// The modal card.
    pub(crate) fn render_settings(
        &mut self,
        view_width: f32,
        view_height: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let lang = self.state.lang;
        let section = self.state.settings_section;
        let generation = self.state.policy_generation;
        let tools_tab = section == 4 || (section == 17 && self.extensions_tab == 5);
        if tools_tab && (!self.caps_ready || self.caps_generation != generation) {
            let built =
                crate::caps::preview_build(self.state.draft(), &self.state.vault, &self.state.mcp);
            self.caps = crate::caps::capabilities(&built.agent);
            self.state.set_tools_schema(built.tools_schema_chars);
            self.state.set_persona_complete(built.persona_complete);
            self.caps_generation = generation;
            self.caps_ready = true;
        }
        if section == 5 && (!self.plugins_ready || self.plugins_generation != generation) {
            let built = crate::caps::build_agent(
                self.state.draft(),
                &self.state.vault,
                &crate::settings::resolve::SessionChoice::default(),
                &self.state.mcp,
            );
            self.plugins = built.plugins;
            self.state.set_tools_schema(built.tools_schema_chars);
            self.state.set_persona_complete(built.persona_complete);
            self.plugins_generation = generation;
            self.plugins_ready = true;
        }

        let query = self.settings_query.trim().to_lowercase();
        let mut list = div().flex().flex_col().gap(px(4.0));
        let mut shown = 0usize;
        // NAV names the rail's cells in display order and section_index
        // resolves each to its pane, so a cell and its pane cannot disagree.
        for (cell, id) in NAV.iter().enumerate() {
            let Some(index) = section_index(id) else {
                continue;
            };
            let (glyph, subtitle_key) = nav_meta(index);
            let title = tr(lang, SECTIONS[index]);
            let subtitle = tr(lang, subtitle_key);
            if !query.is_empty()
                && !title.to_lowercase().contains(&query)
                && !subtitle.to_lowercase().contains(&query)
            {
                continue;
            }
            shown += 1;
            let selected = index == section;
            list = list.child(
                div()
                    .id(SharedString::from(format!("set-{index}")))
                    .debug_selector(move || format!("set-nav-{cell}"))
                    .relative()
                    .h(px(58.0))
                    .px(px(10.0))
                    .rounded(px(12.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(9.0))
                    .cursor_pointer()
                    .when(selected, |row| {
                        row.bg(rgb(theme::blend_into(theme::accent(), theme::page(), 0.88)))
                            .border_1()
                            .border_color(rgb(theme::blend_into(
                                theme::accent(),
                                theme::page(),
                                0.72,
                            )))
                    })
                    .when(!selected, |row| row.hover(|s| s.bg(rgb(theme::hover()))))
                    .when(selected, |row| {
                        row.child(
                            div()
                                .absolute()
                                .left(px(0.0))
                                .top(px(12.0))
                                .bottom(px(12.0))
                                .w(px(3.0))
                                .rounded(px(2.0))
                                .bg(linear_gradient(
                                    180.0,
                                    linear_color_stop(settings_opaque(theme::accent()), 0.0),
                                    linear_color_stop(settings_opaque(0x22D3EE), 1.0),
                                )),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .w(px(30.0))
                            .h(px(30.0))
                            .rounded(px(9.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(selected, |tile| tile.bg(rgb(theme::page())))
                            .child(icon(
                                glyph,
                                15.0,
                                if selected {
                                    theme::accent()
                                } else {
                                    theme::muted()
                                },
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .flex_1()
                            .min_w_0()
                            .child(
                                txt(title, 12.5, theme::text())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_ellipsis(),
                            )
                            .child(
                                txt(subtitle, 9.5, theme::faint())
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .text_ellipsis(),
                            ),
                    )
                    .child(icon(
                        IconName::ChevronRight,
                        12.0,
                        if selected {
                            theme::accent()
                        } else {
                            theme::faint()
                        },
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.state.settings_section = index;
                        cx.notify();
                    })),
            );
        }
        if shown == 0 {
            list = list.child(div().px(px(10.0)).py(px(10.0)).child(txt(
                tr(lang, "settings.noMatch"),
                11.0,
                theme::faint(),
            )));
        }
        let search_field = div()
            .id("settings-search")
            .debug_selector(|| "settings-search".to_string())
            .h(px(36.0))
            .px(px(10.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(rgb(theme::border()))
            .bg(rgb(theme::page()))
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(icon(IconName::Search, 13.0, theme::faint()))
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.settings_search)
                        .appearance(false)
                        .w_full()
                        .h(px(28.0)),
                ),
            )
            .child(
                div()
                    .flex_none()
                    .h(px(18.0))
                    .px(px(4.0))
                    .rounded(px(4.0))
                    .bg(rgb(theme::new_session_fill()))
                    .flex()
                    .items_center()
                    .child(txt("\u{2318}K", 8.5, theme::faint())),
            );
        let runtime = div()
            .debug_selector(|| "settings-runtime".to_string())
            .px(px(8.0))
            .pb(px(4.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(rgb(0x22C55E)))
                    .child(txt(tr(lang, "settings.running"), 11.0, theme::text())),
            )
            .child(txt(
                tr_args(
                    lang,
                    "settings.runtime",
                    &[("version", env!("CARGO_PKG_VERSION").to_string())],
                ),
                9.5,
                theme::faint(),
            ));
        let nav = div()
            .w(px(210.0))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .pt(px(22.0))
            .px(px(12.0))
            .pb(px(14.0))
            .child(search_field)
            .child(list)
            .child(div().flex_1())
            .child(runtime);

        let (title, hint, content) = match section {
            0 => self.section_account(cx),
            1 => self.section_vault(cx),
            2 => self.section_general(cx),
            3 => self.section_models(cx),
            4 => self.section_tools(cx),
            5 => self.section_plugins(cx),
            6 => self.section_shell(cx),
            7 => self.section_agent_loop(cx),
            8 => self.section_mcp(cx),
            9 => self.section_archived(cx),
            10 => self.section_workspaces(cx),
            11 => self.section_context(cx),
            12 => self.section_agent_presets(cx),
            13 => self.section_builtin_plugins(cx),
            14 => self.section_automation(cx),
            15 => self.section_policy(cx),
            16 => self.section_web_search(cx),
            17 => self.section_extensions(cx),
            18 => self.section_decision(cx),
            _ => self.section_policy(cx),
        };

        let nav_section = NAV
            .iter()
            .filter_map(|id| section_index(id))
            .any(|index| index == section);

        // The TOML editor is a focus mode: its code well and Save must be on
        // screen without scrolling, so the hero yields the pane while it is open.
        let hero_section = nav_section && !(section == 12 && self.preset_editor.is_some());
        let hero = if hero_section {
            let (glyph, tint, decor) = settings_hero_meta(section);
            Some(self.settings_hero(glyph, tint, decor, title, hint))
        } else {
            None
        };
        let header_actions =
            (section == 13 && self.plugins_tab == 0).then(|| self.plugins_page_actions(cx));
        let document_action = (section != 0).then(|| self.document_action(cx));
        let header = div()
            .debug_selector(|| "settings-header".to_string())
            .flex_none()
            .h(px(54.0))
            .pt(px(20.0))
            .pl(px(10.0))
            .pr(px(14.0))
            .pb(px(8.0))
            .flex()
            .flex_row()
            .items_start()
            .justify_between()
            .gap(px(8.0))
            .child(if hero_section {
                div().flex_1().into_any_element()
            } else {
                txt(tr(lang, title), 16.0, theme::text())
                    .font_weight(FontWeight::MEDIUM)
                    .flex_1()
                    .min_w_0()
                    .into_any_element()
            })
            .children(header_actions)
            .children(document_action)
            .child(
                div()
                    .id("settings-close")
                    .debug_selector(|| "settings-close".to_string())
                    .w(px(28.0))
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::hover())))
                    .child(icon(IconName::Close, 14.0, theme::text()))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.cancel_settings(cx);
                    })),
            );

        let mut footer = div().pt(px(16.0)).flex().flex_col().gap(px(8.0));
        if section == 0 {
            footer = footer.child(self.account_security_note());
        }
        if let Some(toast) = self.settings_toast.as_ref() {
            footer = footer.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .child(self.settings_toast_pill(toast)),
            );
        }
        let footer = footer.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(div().flex_1().min_w_0())
                .child(
                    div()
                        .id("settings-save")
                        .debug_selector(|| "settings-save".to_string())
                        .h(px(32.0))
                        .px(px(16.0))
                        .rounded(px(9.0))
                        .bg(rgb(theme::accent()))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.9))
                        .child(txt(tr(lang, "settings.save"), 13.0, theme::accent_ink()))
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.save_settings(cx);
                        })),
                ),
        );

        // The Extensions tab strip belongs to the pane, not to the scrolling
        // options box: pinned here, it stays reachable at any scroll offset.
        let tab_strip = if section == 13 {
            Some(self.plugin_tabs(cx))
        } else if section == 17 {
            Some(self.extensions_tabs(cx))
        } else {
            None
        };
        let mut pane = div().flex_1().min_w_0().flex().flex_col().child(header);
        if let Some(tabs) = tab_strip {
            pane = pane.child(div().flex_none().px(px(28.0)).child(tabs));
        }
        pane = pane
            .child(
                div()
                    .id("settings-pane")
                    .debug_selector(|| "settings-pane".to_string())
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.settings_scroll)
                    .px(px(28.0))
                    .pb(px(24.0))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .mb(px(12.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(if hero_section {
                                div().into_any_element()
                            } else {
                                txt(tr(lang, hint), 12.0, theme::faint()).into_any_element()
                            })
                            .when(section == 13 && self.plugins_tab == 0, |row| {
                                row.child(
                                    div()
                                        .id("plugins-page-info")
                                        .debug_selector(|| "plugins-page-info".to_string())
                                        .flex()
                                        .items_center()
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(tr(lang, hint)).build(window, cx)
                                        })
                                        .child(icon(IconName::Info, 12.0, theme::faint())),
                                )
                            }),
                    )
                    .children(hero)
                    .children(content),
            )
            .child(div().flex_none().px(px(28.0)).pb(px(24.0)).child(footer));

        let panel_max = if section == 12 { 1140.0 } else { 920.0 };
        let panel_w = (view_width - 48.0).clamp(320.0, panel_max);
        let panel_h = (view_height - 48.0).clamp(240.0, 800.0);

        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .occlude()
            .on_scroll(cx.listener(|_this, _event, _window, cx| {
                cx.stop_propagation();
            }))
            .bg(rgba(0x0F111580))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("settings-panel")
                    .debug_selector(|| "settings-panel".to_string())
                    .w(px(panel_w))
                    .h(px(panel_h))
                    .rounded(px(28.0))
                    .bg(linear_gradient(
                        160.0,
                        linear_color_stop(settings_opaque(theme::page()), 0.0),
                        linear_color_stop(
                            settings_opaque(theme::blend_into(
                                theme::accent(),
                                theme::page(),
                                0.94,
                            )),
                            1.0,
                        ),
                    ))
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .child(nav)
                    .child(pane),
            )
    }

    /// The save confirmation, drawn in the footer just above the Save control.
    fn settings_toast_pill(&self, toast: &SettingsToast) -> Stateful<Div> {
        let (glyph, ink, wash) = if toast.failed {
            (IconName::TriangleAlert, theme::error(), theme::diff_del())
        } else {
            (IconName::Check, theme::success(), theme::diff_add())
        };
        let label: SharedString = toast.text.clone().into();
        // The label's selector carries the save's generation, so a test can
        // prove a second save REPLACED the first rather than stacking a twin.
        let seq = toast.seq;
        div()
            .id("settings-save-toast")
            .debug_selector(|| "settings-save-toast".to_string())
            .role(Role::Status)
            .aria_label(label.clone())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_h(px(28.0))
            .max_w(px(460.0))
            .px(px(10.0))
            .py(px(4.0))
            .rounded(px(999.0))
            .bg(rgb(wash))
            .child(icon(glyph, 12.0, ink))
            .child(
                txt(label, 13.0, ink)
                    .debug_selector(move || format!("settings-save-toast-{seq}"))
                    .min_w_0(),
            )
    }

    /// A read-only label/value row.
    /// A label plus any trailing control.
    fn settings_control_row(&self, label: &'static str, control: impl IntoElement) -> AnyElement {
        hairline_bottom(
            div()
                .py(px(12.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .border_color(rgb(theme::border_soft()))
                .child(
                    txt(tr(self.state.lang, label), 13.0, theme::text())
                        .font_weight(FontWeight::MEDIUM)
                        .flex_none(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .justify_end()
                        .child(control),
                ),
        )
        .into_any_element()
    }

    /// The persona row the Agent loop pane owns: one always-visible switch
    /// whose help line states what "complete" does to the prompt.
    fn persona_help_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let effective = self.state.effective();
        let on = effective.persona_complete;
        let enabled = !effective.llm_system_prompt().trim().is_empty();
        let owner = persona_owner_label(&effective, &self.state.settings.global, self.state.lang);
        let control = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .debug_selector(|| "persona-owner".to_string())
                    .max_w(px(180.0))
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(rgb(theme::hover()))
                    .child(txt(owner, 11.0, theme::muted()).text_ellipsis()),
            )
            .child(self.switch(
                "persona-complete-toggle",
                on,
                enabled,
                |shell, next, cx| shell.set_persona_complete(next, cx),
                cx,
            ));
        vec![self.preference_row(
            "settings.personaCompleteTitle",
            Some("settings.personaHelp"),
            control,
        )]
    }

    /// A note under the rows.
    fn settings_note(&self, key: &'static str, warning: bool) -> AnyElement {
        txt(
            tr(self.state.lang, key),
            12.0,
            if warning {
                theme::warn()
            } else {
                theme::faint()
            },
        )
        .pt(px(12.0))
        .into_any_element()
    }

    /// The measured Font size row: a two-line label block and the reference's
    /// own 72x36 value stepper - the number alone, its chevrons revealed on
    /// hover - with the `px` unit beside it.
    fn font_size_row(&self, cx: &mut Context<Self>) -> AnyElement {
        self.font_size_setting_row(
            FontSizeRow {
                label: "settings.fontSize",
                hint: "settings.fontSizeHint",
                stepper_id: "font-stepper",
                increase_id: "font-increase",
                decrease_id: "font-decrease",
                value: self.state.draft().global.general.content_font_size,
                min: crate::theme::CONTENT_MIN,
                max: crate::theme::CONTENT_MAX,
                action: font_size_action,
            },
            cx,
        )
    }

    /// The Sidebar font size row: the same measured stepper, editing the
    /// sidebar's own setting rather than the conversation font size.
    fn sidebar_font_size_row(&self, cx: &mut Context<Self>) -> AnyElement {
        self.font_size_setting_row(
            FontSizeRow {
                label: "settings.sidebarFontSize",
                hint: "settings.sidebarFontSizeHint",
                stepper_id: "sidebar-font-stepper",
                increase_id: "sidebar-font-increase",
                decrease_id: "sidebar-font-decrease",
                value: crate::theme::sidebar_font_size(
                    self.state.draft().global.general.sidebar_font_size,
                ),
                min: crate::theme::SIDEBAR_FONT_MIN,
                max: crate::theme::SIDEBAR_FONT_MAX,
                action: sidebar_font_size_action,
            },
            cx,
        )
    }

    /// One font-size stepper row, shared by the conversation and sidebar sizes.
    fn font_size_setting_row(&self, row: FontSizeRow, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let size = row.value;
        let stepper_id = row.stepper_id;
        let group: SharedString = SharedString::from(stepper_id);
        let arrows = div()
            .absolute()
            .right(px(8.0))
            .top(px(6.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .opacity(0.0)
            .group_hover(group.clone(), |s| s.opacity(1.0))
            .child(self.font_step(&row, row.increase_id, 1, cx))
            .child(self.font_step(&row, row.decrease_id, -1, cx));
        let stepper = div()
            .id(group.clone())
            .debug_selector(move || row.stepper_id.to_string())
            .group(group)
            .relative()
            .min_w(px(72.0))
            .h(px(36.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(12.0))
            .bg(rgb(theme::selected_row()))
            .child(txt(format!("{size}"), 14.0, theme::text()))
            .child(arrows);
        hairline_bottom(
            div()
                .py(px(16.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .border_color(rgb(theme::border_soft()))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(4.0))
                        .pr(px(48.0))
                        .child(txt(tr(lang, row.label), 14.0, theme::text()))
                        .child(txt(tr(lang, row.hint), 12.0, theme::faint())),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(stepper)
                        .child(txt(tr(lang, "settings.fontSizeUnit"), 14.0, theme::muted())),
                ),
        )
        .into_any_element()
    }

    /// One chevron of a font-size stepper: the reference's own 17x12 chip at
    /// the measured radius, inert at either end of the range.
    fn font_step(
        &self,
        row: &FontSizeRow,
        id: &'static str,
        delta: i32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let size = row.value as i32;
        let at_end = (size + delta).clamp(row.min as i32, row.max as i32) == size;
        let glyph = if delta > 0 {
            IconName::ChevronUp
        } else {
            IconName::ChevronDown
        };
        let action = row.action;
        let button = div()
            .id(SharedString::from(id))
            .debug_selector(move || id.to_string())
            .w(px(17.0))
            .h(px(12.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .bg(rgb(theme::page()))
            .child(icon(
                glyph,
                9.0,
                if at_end {
                    theme::faint()
                } else {
                    theme::text()
                },
            ));
        if at_end {
            return button.into_any_element();
        }
        button
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::hover())))
            .on_click(cx.listener(move |this, _event, _window, cx| action(this, delta, cx)))
            .into_any_element()
    }

    /// The measured Appearance row: three cubes, an icon over its label, in the
    /// reference's wrapping row. The selected cube takes its platform fill and a
    /// stronger border; the others keep the hairline and fill on hover.
    fn appearance_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let current = self.state.draft().global.general.theme_mode.clone();
        let cubes = [
            ("light", IconName::Sun, "settings.modeLight"),
            ("dark", IconName::Moon, "settings.modeDark"),
            ("system", IconName::Monitor, "settings.modeSystem"),
        ];
        let mut row = div().flex().flex_row().flex_wrap().gap(px(8.0));
        for (id, glyph, key) in cubes {
            let selected = current == id;
            let pick = id.to_string();
            row = row.child(hairline_all(
                div()
                    .id(SharedString::from(format!("theme-cube-{id}")))
                    .debug_selector(move || format!("theme-cube-{id}"))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .flex_basis(px(170.0))
                    .flex_grow(1.0)
                    .flex_shrink(1.0)
                    .gap(px(4.0))
                    .px(px(32.0))
                    .py(px(20.0))
                    .rounded(px(20.0))
                    .border_color(rgb(if selected {
                        theme::border_strong()
                    } else {
                        theme::border()
                    }))
                    .when(selected, |el| el.bg(rgb(theme::selected_row())))
                    .cursor_pointer()
                    .when(!selected, |el| el.hover(|s| s.bg(rgb(theme::hover()))))
                    .child(icon(glyph, 16.0, theme::text()))
                    .child(txt(tr(lang, key), 14.0, theme::text()))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        theme_action(this, &pick, cx);
                    })),
            ));
        }
        hairline_bottom(
            div()
                .py(px(16.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .border_color(rgb(theme::border_soft()))
                .child(txt(tr(lang, "settings.appearance"), 14.0, theme::text()))
                .child(row),
        )
        .into_any_element()
    }

    /// An editable text field, with an optional hint line under its label.
    fn input_row(
        &self,
        label: &'static str,
        hint: Option<&'static str>,
        input: &Entity<InputState>,
        field: Field,
        cx: &mut Context<Shell>,
    ) -> AnyElement {
        self.field_row(label, hint, input, false, field, cx)
    }

    /// The installed font families on offer, sorted by the theme's cached list.
    fn installed_font_families(&self, cx: &App) -> Vec<String> {
        theme::installed_font_families(cx)
    }

    /// A font-family picker: the same label, hint and full-width field shape as
    /// a text input, opened as a menu of the installed families.
    fn font_family_row(&self, row: FontFamilyRow<'_>, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let shell = cx.entity();
        let default_label = tr(lang, row.placeholder).to_string();
        let current = row.current.trim().to_string();
        let shown = if current.is_empty() {
            default_label.clone()
        } else {
            current.clone()
        };
        let entries: Vec<String> = row.fonts.to_vec();
        let selected = current.clone();
        let action = row.action;
        let label = row.label;
        let hint = row.hint;
        let control = Button::new(SharedString::from(row.id))
            .ghost()
            .w_full()
            .h(px(34.0))
            .px(px(12.0))
            .rounded(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .cursor_pointer()
            .child(
                txt(shown, 14.0, theme::text())
                    .truncate()
                    .flex_1()
                    .min_w_0()
                    .into_any_element(),
            )
            .child(icon(IconName::ChevronDown, 12.0, theme::caption()))
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                let mut menu = menu
                    .min_w(px(220.0))
                    .max_w(px(360.0))
                    .max_h(px(320.0))
                    .scrollable(true);
                let pick_default = shell.clone();
                menu = menu.item(
                    PopupMenuItem::new(default_label.clone())
                        .checked(selected.is_empty())
                        .on_click(move |_, _window, cx| {
                            pick_default.update(cx, |this, cx| action(this, "", cx));
                        }),
                );
                for font in &entries {
                    let pick = shell.clone();
                    let value = font.clone();
                    let chosen = selected == *font;
                    menu = menu.item(PopupMenuItem::new(font.clone()).checked(chosen).on_click(
                        move |_, _window, cx| {
                            pick.update(cx, |this, cx| action(this, &value, cx));
                        },
                    ));
                }
                menu
            });
        hairline_bottom(
            div()
                .py(px(12.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .border_color(rgb(theme::border_soft()))
                .child(
                    div().flex().flex_row().items_center().gap(px(8.0)).child(
                        txt(tr(lang, label), 13.0, theme::text())
                            .font_weight(FontWeight::MEDIUM)
                            .flex_1()
                            .min_w_0(),
                    ),
                )
                .child(txt(tr(lang, hint), 12.0, theme::faint()))
                .child(hairline_all(
                    div()
                        .debug_selector(move || format!("field-{label}"))
                        .min_h(px(34.0))
                        .rounded(px(12.0))
                        .flex()
                        .items_center()
                        .bg(rgb(theme::new_session_fill()))
                        .border_color(rgb(theme::border()))
                        .child(control),
                )),
        )
        .into_any_element()
    }

    /// The shared shape of the two: a label over a bordered, borderless-inner
    /// field.
    fn field_row(
        &self,
        label: &'static str,
        hint: Option<&'static str>,
        input: &Entity<InputState>,
        secret: bool,
        field: Field,
        cx: &mut Context<Shell>,
    ) -> AnyElement {
        let control = Input::new(input).appearance(false);
        let control = if secret {
            control
                .content_type(InputContentType::Password)
                .mask_toggle()
        } else {
            control
        };
        let default = field.default_text();
        let current = input.read(cx).value();
        let overridden = current.as_ref() != default.as_str();
        let mut header = div().flex().flex_row().items_center().gap(px(8.0)).child(
            txt(tr(self.state.lang, label), 13.0, theme::text())
                .font_weight(FontWeight::MEDIUM)
                .flex_1()
                .min_w_0(),
        );
        if overridden {
            let reset_input = input.clone();
            header = header
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(rgb(theme::hover()))
                        .child(txt(
                            tr(self.state.lang, "settings.overridden"),
                            11.0,
                            theme::muted(),
                        )),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("reset-{label}")))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::hover())))
                        .child(txt(
                            tr(self.state.lang, "settings.reset"),
                            12.0,
                            theme::muted(),
                        ))
                        .on_click(cx.listener(move |_this, _event, window, cx| {
                            set(&reset_input, default.clone(), window, cx);
                            cx.notify();
                        })),
                );
        }
        hairline_bottom(
            div()
                .py(px(12.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .border_color(rgb(theme::border_soft()))
                .child(header)
                .children(hint.map(|key| txt(tr(self.state.lang, key), 12.0, theme::faint())))
                .child(hairline_all(
                    div()
                        .debug_selector(move || format!("field-{label}"))
                        .min_h(px(34.0))
                        .rounded(px(12.0))
                        .px(px(12.0))
                        .flex()
                        .items_center()
                        .bg(rgb(theme::new_session_fill()))
                        .border_color(rgb(theme::border()))
                        .child(control),
                )),
        )
        .into_any_element()
    }

    /// Account: identity, paths, the file and the local-only promise.
    fn section_account(
        &self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let identity = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(txt(tr(lang, "side.local"), 12.0, theme::text()))
            .child(
                div()
                    .h(px(20.0))
                    .px(px(7.0))
                    .rounded(px(999.0))
                    .bg(rgb(theme::soft(theme::success())))
                    .flex()
                    .items_center()
                    .child(txt(
                        tr(lang, "settings.localMachine"),
                        9.5,
                        theme::success(),
                    )),
            );
        let config_path = crate::settings::settings_path().display().to_string();
        let data_dir = crate::settings::dir().display().to_string();
        let config_open =
            self.account_open_button("settings-account-open-config", IconName::FileText, true, cx);
        let data_open = self.account_open_button(
            "settings-account-open-data",
            IconName::FolderOpen,
            false,
            cx,
        );
        let basic = self.settings_card(
            IconName::Info,
            "settings.basicInfo",
            None,
            vec![
                self.account_info_row(
                    IconName::User,
                    "settings.identity",
                    identity.into_any_element(),
                    None,
                ),
                self.account_info_row(
                    IconName::Layers,
                    "settings.version",
                    txt(env!("CARGO_PKG_VERSION"), 12.0, theme::text()).into_any_element(),
                    None,
                ),
                self.account_info_row(
                    IconName::FileText,
                    "settings.configFile",
                    txt(config_path, 11.5, theme::text())
                        .text_ellipsis()
                        .into_any_element(),
                    Some(config_open),
                ),
                self.account_info_row(
                    IconName::Database,
                    "settings.dataDir",
                    txt(data_dir, 11.5, theme::text())
                        .text_ellipsis()
                        .into_any_element(),
                    Some(data_open),
                ),
            ],
        );

        let loaded_at = self
            .settings_activity_at
            .filter(|at| *at > 0)
            .map(crate::state::local_stamp)
            .unwrap_or_else(|| "—".to_string());
        let refresh = div()
            .id("settings-refresh-activity")
            .debug_selector(|| "settings-refresh-activity".to_string())
            .h(px(26.0))
            .px(px(9.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .flex()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(icon(IconName::RefreshCw, 11.0, theme::muted()))
            .child(txt(tr(lang, "settings.refresh"), 10.5, theme::muted()))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.settings_activity_at = settings_activity_at();
                cx.notify();
            }));
        let activity = self.settings_card(
            IconName::Clock,
            "settings.recentActivity",
            Some(refresh.into_any_element()),
            vec![
                div()
                    .py(px(10.0))
                    .flex()
                    .items_start()
                    .gap(px(9.0))
                    .child(
                        div()
                            .mt(px(5.0))
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded_full()
                            .bg(rgb(theme::success())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(txt(
                                tr(lang, "settings.activityConfigLoaded"),
                                12.0,
                                theme::text(),
                            ))
                            .child(txt(loaded_at, 10.5, theme::faint())),
                    )
                    .into_any_element(),
            ],
        );

        let mut content = vec![basic, activity];
        if self.config_open_failed {
            content.insert(
                1,
                div()
                    .w_full()
                    .mb(px(10.0))
                    .px(px(4.0))
                    .child(txt(tr(lang, "settings.revealFailed"), 11.0, theme::error()))
                    .into_any_element(),
            );
        }
        ("settings.account", "settings.accountHint", content)
    }

    /// The Account page's local-only note, pinned above the Save bar.
    fn account_security_note(&self) -> AnyElement {
        let lang = self.state.lang;
        div()
            .debug_selector(|| "settings-account-local-note".to_string())
            .w_full()
            .px(px(16.0))
            .py(px(13.0))
            .rounded(px(16.0))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .bg(rgb(theme::blend_into(theme::accent(), theme::page(), 0.92)))
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(icon(IconName::ShieldCheck, 19.0, theme::accent()))
            .child(txt(tr(lang, "settings.localOnly"), 11.5, theme::muted()).flex_1())
            .into_any_element()
    }

    /// The gradient card every settings section will lead with.
    fn settings_hero(
        &self,
        glyph: IconName,
        tint: u32,
        decor: IconName,
        title_key: &'static str,
        hint_key: &'static str,
    ) -> AnyElement {
        let lang = self.state.lang;
        let accent = theme::accent();
        let cyan = 0x22D3EE;
        let violet = 0x7C5CFC;
        let start = theme::blend_into(accent, theme::page(), 0.88);
        let end = theme::blend_into(cyan, theme::page(), 0.90);
        let glow_a = theme::blend_into(accent, theme::page(), 0.58);
        let glow_b = theme::blend_into(0x2DD4BF, theme::page(), 0.72);
        let rim = theme::blend_into(violet, theme::page(), 0.70);
        // The dark card is the tint at 12% over the page, where a white mark
        // carries no identity: the glyph takes the section colour lifted off
        // it, while the light theme keeps the reference's white-on-tint mark.
        let glyph_ink = if theme::is_dark() {
            theme::lift(tint, 0.35)
        } else {
            0xFFFFFF
        };
        let inner = div()
            .relative()
            .w_full()
            .h(px(152.0))
            .rounded(px(21.0))
            .overflow_hidden()
            .bg(linear_gradient(
                135.0,
                linear_color_stop(settings_opaque(start), 0.0),
                linear_color_stop(settings_opaque(end), 1.0),
            ))
            .child(
                div()
                    .absolute()
                    .right(px(-52.0))
                    .top(px(-62.0))
                    .w(px(210.0))
                    .h(px(210.0))
                    .rounded_full()
                    .bg(rgb(glow_a))
                    .opacity(0.38),
            )
            .child(
                div()
                    .absolute()
                    .right(px(-34.0))
                    .bottom(px(-70.0))
                    .w(px(184.0))
                    .h(px(184.0))
                    .rounded_full()
                    .bg(rgb(glow_b))
                    .opacity(0.34),
            )
            .child(
                div()
                    .absolute()
                    .right(px(10.0))
                    .top(px(12.0))
                    .w(px(126.0))
                    .h(px(126.0))
                    .rounded_full()
                    .border_1()
                    .border_color(rgba(0xFFFFFF3D)),
            )
            .child(
                div()
                    .absolute()
                    .right(px(40.0))
                    .top(px(42.0))
                    .w(px(66.0))
                    .h(px(66.0))
                    .rounded_full()
                    .border_1()
                    .border_color(rgba(0xFFFFFF2E)),
            )
            .child(
                div()
                    .absolute()
                    .right(px(18.0))
                    .top(px(4.0))
                    .opacity(0.34)
                    .child(icon(decor, 104.0, accent)),
            )
            .child(
                div()
                    .absolute()
                    .right(px(148.0))
                    .top(px(28.0))
                    .w(px(5.0))
                    .h(px(5.0))
                    .rounded_full()
                    .bg(rgb(0xFFFFFF))
                    .opacity(0.8),
            )
            .child(
                div()
                    .absolute()
                    .right(px(122.0))
                    .bottom(px(30.0))
                    .w(px(3.0))
                    .h(px(3.0))
                    .rounded_full()
                    .bg(rgb(0xFFFFFF))
                    .opacity(0.65),
            )
            .child(
                div()
                    .relative()
                    .h_full()
                    .p(px(22.0))
                    .flex()
                    .items_center()
                    .gap(px(18.0))
                    .child(
                        div()
                            .flex_none()
                            .w(px(62.0))
                            .h(px(62.0))
                            .rounded(px(999.0))
                            .bg(if theme::is_dark() {
                                linear_gradient(
                                    140.0,
                                    linear_color_stop(rgba(0xFFFFFF0D), 0.0),
                                    linear_color_stop(rgba(0xFFFFFF04), 1.0),
                                )
                            } else {
                                linear_gradient(
                                    140.0,
                                    linear_color_stop(settings_opaque(tint), 0.0),
                                    linear_color_stop(
                                        settings_opaque(theme::blend_into(tint, 0xFFFFFF, 0.35)),
                                        1.0,
                                    ),
                                )
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(glyph, 29.0, glyph_ink)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .flex_1()
                            .min_w_0()
                            .pr(px(104.0))
                            .child(
                                txt(tr(lang, title_key), 24.0, theme::text())
                                    .font_weight(FontWeight::MEDIUM),
                            )
                            .child(txt(tr(lang, hint_key), 12.0, theme::muted()))
                            .child(
                                div()
                                    .debug_selector(|| "settings-hero-local".to_string())
                                    .mt(px(2.0))
                                    .self_start()
                                    .h(px(22.0))
                                    .px(px(8.0))
                                    .rounded(px(999.0))
                                    .bg(rgb(theme::page()))
                                    .border_1()
                                    .border_color(rgb(rim))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .w(px(6.0))
                                            .h(px(6.0))
                                            .rounded_full()
                                            .bg(rgb(theme::success())),
                                    )
                                    .child(txt(tr(lang, "settings.heroLocal"), 8.5, accent)),
                            ),
                    ),
            );
        div()
            .debug_selector(|| "settings-hero".to_string())
            .w_full()
            .mb(px(14.0))
            .p(px(1.5))
            .rounded(px(23.0))
            .bg(linear_gradient(
                120.0,
                linear_color_stop(settings_opaque(accent), 0.0),
                linear_color_stop(settings_opaque(cyan), 1.0),
            ))
            .child(inner)
            .into_any_element()
    }

    /// A white card with an icon-and-title header over its rows.
    fn settings_card(
        &self,
        glyph: IconName,
        title_key: &'static str,
        action: Option<AnyElement>,
        rows: Vec<AnyElement>,
    ) -> AnyElement {
        let lang = self.state.lang;
        div()
            .w_full()
            .mb(px(14.0))
            .p(px(18.0))
            .rounded(px(18.0))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .bg(rgb(theme::page()))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .mb(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .child(
                        div()
                            .w(px(30.0))
                            .h(px(30.0))
                            .rounded(px(9.0))
                            .bg(rgb(theme::soft(theme::accent())))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(glyph, 15.0, theme::accent())),
                    )
                    .child(
                        txt(tr(lang, title_key), 13.5, theme::text())
                            .font_weight(FontWeight::MEDIUM)
                            .flex_1(),
                    )
                    .children(action),
            )
            .children(rows)
            .into_any_element()
    }

    /// One label/value row inside a settings card.
    fn account_info_row(
        &self,
        glyph: IconName,
        label_key: &'static str,
        value: AnyElement,
        action: Option<AnyElement>,
    ) -> AnyElement {
        let lang = self.state.lang;
        hairline_bottom(
            div()
                .h(px(50.0))
                .flex()
                .items_center()
                .gap(px(10.0))
                .border_color(rgb(theme::border_soft()))
                .child(icon(glyph, 16.0, theme::muted()))
                .child(
                    txt(tr(lang, label_key), 12.5, theme::text())
                        .font_weight(FontWeight::MEDIUM)
                        .w(px(120.0)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .justify_end()
                        .child(value),
                )
                .children(action),
        )
        .into_any_element()
    }

    /// The outline Open control the Account paths carry.
    fn account_open_button(
        &self,
        id: &'static str,
        glyph: IconName,
        config: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .h(px(28.0))
            .px(px(10.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(theme::border()))
            .flex()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(icon(glyph, 11.0, theme::accent()))
            .child(txt(tr(lang, "settings.open"), 10.5, theme::accent()))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                if config {
                    this.open_config(cx);
                } else {
                    this.open_data_dir(cx);
                }
            }))
            .into_any_element()
    }

    /// The header's Open-configuration-file action, measured from the
    /// reference's own `SettingsDocumentAction`: an error line beside an
    /// outline button, and no action at all while the file cannot be reached.
    fn document_action(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let failed = self.config_open_failed;
        let mut action = div()
            .debug_selector(|| "settings-open-config-action".to_string())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .min_w_0();
        if failed {
            action = action.child(
                div()
                    .debug_selector(|| "settings-open-config-error".to_string())
                    .max_w(px(180.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(txt(tr(lang, "settings.revealFailed"), 12.0, theme::error())),
            );
        }
        action
            .child(
                div()
                    .id("settings-open-config")
                    .debug_selector(|| "settings-open-config".to_string())
                    .h(px(28.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::hover())))
                    .child(txt(tr(lang, "settings.openConfig"), 13.0, theme::text()))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.open_config(cx);
                    })),
            )
            .into_any_element()
    }

    /// The reference's shared settings-row anatomy.
    fn preference_row(
        &self,
        title: &'static str,
        desc: Option<&'static str>,
        control: impl IntoElement,
    ) -> AnyElement {
        hairline_bottom(
            div()
                .py(px(16.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .border_color(rgb(theme::border_soft()))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .gap(px(4.0))
                        .min_w_0()
                        .pr(px(48.0))
                        .child(txt(tr(self.state.lang, title), 14.0, theme::text()))
                        .children(
                            desc.map(|key| txt(tr(self.state.lang, key), 12.0, theme::faint())),
                        ),
                )
                .child(control),
        )
        .into_any_element()
    }

    /// The reference's own toggle, measured from `Switch.module.css`: a 36x20
    /// track at a 999px radius and a 2px pad over a 16px thumb that slides 16px,
    /// filled with brand-primary while checked and bordered in border-l3 while
    /// not. gpui-kit ships no Switch, so this is a hand-built `role="switch"`
    /// equivalent with the reference's own click rule (toggle on press).
    pub(crate) fn switch<F>(
        &self,
        id: impl Into<SharedString>,
        checked: bool,
        enabled: bool,
        action: F,
        cx: &mut Context<Self>,
    ) -> AnyElement
    where
        F: Fn(&mut Shell, bool, &mut Context<Shell>) + 'static,
    {
        let fill = if checked {
            theme::accent()
        } else {
            theme::border_strong()
        };
        let label: SharedString = id.into();
        let selector = label.to_string();
        div()
            .id(label)
            .debug_selector(move || selector.clone())
            .flex_none()
            .w(px(36.0))
            .h(px(20.0))
            .p(px(2.0))
            .rounded(px(999.0))
            .bg(rgb(fill))
            .when(enabled, |track| track.cursor_pointer())
            .when(!enabled, |track| track.opacity(0.5))
            .child(
                div()
                    .w(px(16.0))
                    .h(px(16.0))
                    .rounded(px(999.0))
                    .bg(rgb(theme::page()))
                    .when(checked, |thumb| thumb.ml(px(16.0))),
            )
            .on_click(cx.listener(move |this, _event, _window, cx| {
                cx.stop_propagation();
                action(this, !checked, cx);
            }))
            .into_any_element()
    }

    /// The reference's select control, measured from `PreferenceRow.module.css`:
    /// `height:36px`, `border-radius:radius-md`, `padding:0 14px`, a 12px gap,
    /// 14/22 label-primary over the module-platform fill, the value then a
    /// chevron, and the option list anchored to the row's end.
    fn select_row(&self, row: SelectRow, cx: &mut Context<Self>) -> AnyElement {
        self.select_row_with_value(row, None, cx)
    }

    /// A select row whose value line may show a resolved string instead of the
    /// current option's label.
    fn select_row_with_value(
        &self,
        row: SelectRow,
        shown: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let SelectRow {
            id,
            title,
            desc,
            current,
            options,
            action,
        } = row;
        let current = current.as_str();
        let options = options.as_slice();
        let shell = cx.entity();
        let value = shown.unwrap_or_else(|| {
            options
                .iter()
                .find(|(key, _)| *key == current)
                .map(|(_, text)| text.clone())
                .unwrap_or_else(|| current.to_string())
        });
        // The kit's menu builder is `'static`, so the option list and the
        // selected key are owned before they are captured.
        let entries: Vec<(&'static str, String)> = options.to_vec();
        let selected = current.to_string();
        let control = Button::new(SharedString::from(id))
            .ghost()
            .h(px(36.0))
            .px(px(14.0))
            .rounded(px(12.0))
            .flex()
            .items_center()
            .gap(px(12.0))
            .bg(rgb(theme::selected_row()))
            .cursor_pointer()
            .child(txt(value, 14.0, theme::text()))
            .child(icon(IconName::ChevronDown, 12.0, theme::caption()))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let mut menu = menu.min_w(px(220.0));
                for (key, text) in entries.iter() {
                    let pick = shell.clone();
                    let key = *key;
                    menu = menu.item(
                        PopupMenuItem::new(text.clone())
                            .checked(*key == selected)
                            .on_click(move |_, _window, cx| {
                                pick.update(cx, |this, cx| action(this, key, cx))
                            }),
                    );
                }
                menu
            });
        self.preference_row(title, desc, control)
    }

    /// The reference's ShortcutsRow control, measured: a 36-tall button on the
    /// module-platform fill at radius-md with a 90px minimum width, holding the
    /// `shortcuts.view` label.
    fn shortcuts_row(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let control = div()
            .id("shortcuts-open")
            .debug_selector(|| String::from("shortcuts-open"))
            .flex_none()
            .h(px(36.0))
            .min_w(px(90.0))
            .px(px(14.0))
            .rounded(px(12.0))
            .bg(rgb(theme::selected_row()))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::hover())))
            .child(txt(tr(lang, "settings.shortcutsView"), 14.0, theme::text()))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.shortcuts_open = !this.shortcuts_open;
                cx.notify();
            }));
        self.preference_row(
            "settings.shortcutsTitle",
            Some("settings.shortcutsDescription"),
            control,
        )
    }

    /// The reference's `CurrentVersionRow`: one text node and no control.
    fn current_version_row(&self) -> AnyElement {
        hairline_bottom(
            div()
                .debug_selector(|| String::from("general-item-current-version"))
                .py(px(16.0))
                .flex()
                .items_center()
                .border_color(rgb(theme::border_soft()))
                .child(txt(
                    tr_args(
                        self.state.lang,
                        "settings.general.currentVersion",
                        &[("version", env!("CARGO_PKG_VERSION").to_string())],
                    ),
                    12.0,
                    theme::faint(),
                )),
        )
        .into_any_element()
    }

    /// The profile segment of the federation row, for a non-default node.
    fn federation_profile_suffix(lang: crate::i18n::Lang, profile: &str) -> String {
        tr_args(
            lang,
            "settings.general.federationProfile",
            &[("profile", profile.to_string())],
        )
    }

    /// The text of the federation row, with or without a running node.
    fn federation_text(
        lang: crate::i18n::Lang,
        status: Option<(&str, usize, usize, usize)>,
        enabled: bool,
        last: Option<(&str, &str)>,
    ) -> String {
        let value = match status {
            Some((node, peers, remote, delegations)) => tr_args(
                lang,
                "settings.general.federationRunning",
                &[
                    ("node", node.to_string()),
                    ("peers", peers.to_string()),
                    ("remote", remote.to_string()),
                    ("delegations", delegations.to_string()),
                ],
            ),
            None if enabled => tr(lang, "settings.general.federationFailed"),
            None => tr(lang, "settings.general.federationOff"),
        };
        let mut text = format!("{} · {}", tr(lang, "settings.general.federation"), value);
        if let Some((operation, outcome)) = last {
            // The newest decision, read once at launch: the pane never opens
            // the log, and the row still says what this node did last.
            text.push_str(" · ");
            text.push_str(&tr_args(
                lang,
                "settings.general.federationRecent",
                &[
                    ("operation", operation.to_string()),
                    ("outcome", outcome.to_string()),
                ],
            ));
        }
        text
    }

    /// One display line per enrolled peer, from the launch-time snapshot.
    fn federation_peer_line(
        lang: crate::i18n::Lang,
        peer: &crate::state::FederationPeerView,
    ) -> String {
        let short: String = peer.node.chars().take(10).collect();
        let name = peer
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(short.as_str())
            .to_string();
        let state = match peer.state.as_str() {
            "trusted" => tr(lang, "settings.general.peerTrusted"),
            "pending" => tr(lang, "settings.general.peerPending"),
            _ => tr(lang, "settings.general.peerRevoked"),
        };
        tr_args(
            lang,
            "settings.general.federationPeer",
            &[
                ("node", name),
                ("state", state),
                ("grants", peer.grants.to_string()),
            ],
        )
    }

    /// The enrolled peers under the federation row; no peers means no block.
    fn federation_peers_block(&self) -> Option<AnyElement> {
        if self.state.federation_peers.is_empty() {
            return None;
        }
        let lang = self.state.lang;
        let mut column = div().flex().flex_col().gap(px(4.0)).py(px(8.0));
        for peer in self.state.federation_peers.iter().take(5) {
            column = column.child(txt(
                Self::federation_peer_line(lang, peer),
                12.0,
                theme::faint(),
            ));
        }
        Some(
            hairline_bottom(column)
                .debug_selector(|| String::from("general-item-federation-peers"))
                .into_any_element(),
        )
    }
    /// A read-only line for the federation node, like the version row: it
    /// reports what the process is, not a control the reader could flip here.
    fn federation_row(&self) -> AnyElement {
        let lang = self.state.lang;
        let last = self
            .state
            .federation_recent
            .last()
            .map(|event| (event.operation.as_str(), event.outcome.as_str()));
        let mut text = match crate::federation_node::running() {
            Some(runtime) => {
                let node = runtime.node_id().to_string();
                let short: String = node.chars().take(8).collect();
                Self::federation_text(
                    lang,
                    Some((
                        &short,
                        // Presence, not catalogues: a linked peer that exposes
                        // no capability is still a peer.
                        runtime.announced_peers().len(),
                        runtime.remote_capabilities(),
                        runtime.active_delegations(),
                    )),
                    true,
                    last,
                )
            }
            None => Self::federation_text(
                lang,
                None,
                self.state.settings.global.federation.enabled,
                last,
            ),
        };
        let profile = self.state.settings.federation_profile();
        if profile != crate::federation::DEFAULT_PROFILE {
            text.push_str(" · ");
            text.push_str(&Self::federation_profile_suffix(lang, &profile));
        }
        hairline_bottom(
            div()
                .debug_selector(|| String::from("general-item-federation"))
                .py(px(16.0))
                .flex()
                .items_center()
                .border_color(rgb(theme::border_soft()))
                .child(txt(text, 12.0, theme::faint())),
        )
        .into_any_element()
    }
    /// The General permission row's value line and the selector naming the
    /// effective mode it reports.
    pub(crate) fn permission_row_display(&self) -> (String, String) {
        let resolution = self.state.effective().permission;
        let selector = format!("set-perm-{}", resolution.effective);
        (
            super::composer::permission_chip_text(self.state.lang, &resolution),
            selector,
        )
    }

    /// General: the reference's own rows in its own order.
    fn section_general(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let draft = self.state.draft().clone();
        let fonts = self.installed_font_families(cx);
        let permission = draft.workspace.agent.permission.clone();
        let (permission_value, permission_selector) = self.permission_row_display();
        let language = if self.state.lang == Lang::Zh {
            "zh"
        } else {
            "en"
        };
        let transcript = draft.global.general.transcript_view.clone();
        let links = draft.global.general.link_opening.clone();
        let enter = draft.global.general.composer_enter.clone();
        let performance = draft.global.general.performance_usage.clone();
        let developer_tools = draft.global.general.developer_tools;
        let failed = self.developer_tools_failed;
        let network = super::permission::NetworkFacts::for_workspace(&self.state);
        // The COMMITTED heel switch is a fact about every future session, so
        // the permission options must state the release it resolves to.
        let sandbox_on = self.state.settings.global.general.sandbox_active();
        let permission_row = div()
            .debug_selector(move || permission_selector)
            .child(self.select_row_with_value(
                SelectRow {
                    id: "set-perm",
                    title: "settings.permission",
                    desc: Some("permission.description"),
                    current: permission,
                    options: vec![
                        (
                            crate::caps::READ_ONLY,
                            permission_option_text(
                                lang,
                                crate::caps::READ_ONLY,
                                sandbox_on,
                                &network,
                            ),
                        ),
                        (
                            crate::caps::WORKSPACE_WRITE,
                            permission_option_text(
                                lang,
                                crate::caps::WORKSPACE_WRITE,
                                sandbox_on,
                                &network,
                            ),
                        ),
                        (
                            crate::caps::FULL_ACCESS,
                            permission_option_text(
                                lang,
                                crate::caps::FULL_ACCESS,
                                sandbox_on,
                                &network,
                            ),
                        ),
                    ],
                    action: permission_action,
                },
                Some(permission_value),
                cx,
            ))
            .into_any_element();
        let mut rows = vec![
            permission_row,
            self.sandbox_pointer_row(self.state.settings.global.general.sandbox_active(), cx),
            self.select_row(
                SelectRow {
                    id: "set-lang",
                    title: "settings.language",
                    // The one measured row with no description line.
                    desc: None,
                    current: language.to_string(),
                    options: vec![
                        ("en", String::from("English")),
                        ("zh", String::from("中文")),
                    ],
                    action: language_action,
                },
                cx,
            ),
            self.appearance_row(cx),
            self.font_size_row(cx),
            self.sidebar_font_size_row(cx),
            self.font_family_row(
                FontFamilyRow {
                    id: "set-ui-font",
                    label: "settings.uiFont",
                    hint: "settings.uiFontHint",
                    placeholder: "settings.uiFontPlaceholder",
                    current: draft.global.general.ui_font_family.clone(),
                    fonts: &fonts,
                    action: ui_font_action,
                },
                cx,
            ),
            self.font_family_row(
                FontFamilyRow {
                    id: "set-code-font",
                    label: "settings.codeFont",
                    hint: "settings.codeFontHint",
                    placeholder: "settings.codeFontPlaceholder",
                    current: draft.global.general.code_font_family.clone(),
                    fonts: &fonts,
                    action: code_font_action,
                },
                cx,
            ),
            self.select_row(
                SelectRow {
                    id: "set-transcript",
                    title: "settings.transcriptTitle",
                    desc: Some("settings.transcriptDescription"),
                    current: transcript,
                    options: vec![
                        ("compact", tr(lang, "settings.transcriptCompact")),
                        ("standard", tr(lang, "settings.transcriptStandard")),
                        ("detailed", tr(lang, "settings.transcriptDetailed")),
                        ("verbose", tr(lang, "settings.transcriptVerbose")),
                    ],
                    action: transcript_action,
                },
                cx,
            ),
            self.developer_tools_row(developer_tools, failed, cx),
            self.shortcuts_row(cx),
            self.select_row(
                SelectRow {
                    id: "set-links",
                    title: "settings.linksTitle",
                    desc: Some("settings.linksDescription"),
                    current: links,
                    options: vec![
                        ("sidebar", tr(lang, "settings.linksSidebar")),
                        ("new-tab", tr(lang, "settings.linksNewTab")),
                    ],
                    action: link_opening_action,
                },
                cx,
            ),
            self.select_row(
                SelectRow {
                    id: "set-enter",
                    title: "settings.enterTitle",
                    desc: Some("settings.enterDescription"),
                    current: enter,
                    options: vec![
                        ("queue", tr(lang, "settings.enterQueue")),
                        ("steer", tr(lang, "settings.enterSteer")),
                    ],
                    action: composer_enter_action,
                },
                cx,
            ),
            self.select_row(
                SelectRow {
                    id: "set-perf",
                    title: "settings.performanceTitle",
                    desc: Some("settings.performanceDescription"),
                    current: performance,
                    options: vec![
                        ("compact", tr(lang, "settings.performanceCompact")),
                        ("detailed", tr(lang, "settings.performanceDetailed")),
                    ],
                    action: performance_usage_action,
                },
                cx,
            ),
            self.current_version_row(),
            self.federation_row(),
        ];
        if let Some(peers) = self.federation_peers_block() {
            rows.push(peers);
        }
        if self.shortcuts_open {
            rows.push(self.shortcuts_disclosure(cx));
        }
        ("settings.general", "settings.generalHint", rows)
    }

    /// The Show coding view row: the 24px-gap variant of the shared anatomy,
    /// whose error line is the reference's own `developerTools.error`.
    fn developer_tools_row(&self, on: bool, failed: bool, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let mut text = div()
            .flex()
            .flex_col()
            .flex_1()
            .gap(px(4.0))
            .min_w_0()
            .pr(px(48.0))
            .child(txt(
                tr(lang, "settings.developerToolsTitle"),
                14.0,
                theme::text(),
            ))
            .child(txt(
                tr(lang, "settings.developerToolsDescription"),
                12.0,
                theme::faint(),
            ));
        if failed {
            text = text.child(txt(
                tr(lang, "settings.developerToolsError"),
                12.0,
                theme::error(),
            ));
        }
        hairline_bottom(
            div()
                .py(px(16.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(24.0))
                .border_color(rgb(theme::border_soft()))
                .child(text)
                .child(self.switch(
                    "settings-developer-tools",
                    on,
                    true,
                    developer_tools_action,
                    cx,
                )),
        )
        .into_any_element()
    }

    /// What the reference's Keyboard shortcuts row opens, in the only form this
    /// shell can honour: gpui-kit's keymap holds no bindings here (`bind_keys` is
    /// never called in this crate), so there is nothing to edit and the row says
    /// so with the reference's own `shortcuts.unbound` wording rather than
    /// opening an empty editor.
    fn shortcuts_disclosure(&self, cx: &Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let keys: Vec<String> = {
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            keymap
                .bindings()
                .map(|binding| {
                    let chord: Vec<String> = binding
                        .keystrokes()
                        .iter()
                        .map(|stroke| stroke.inner().unparse(host_operating_system()))
                        .collect();
                    format!("{}  {}", chord.join(" "), binding.action().name())
                })
                .collect()
        };
        let mut body = div().flex().flex_col().gap(px(6.0)).pb(px(16.0));
        if keys.is_empty() {
            body = body.child(txt(
                tr(lang, "settings.shortcutsUnbound"),
                12.0,
                theme::faint(),
            ));
        } else {
            for line in keys {
                body = body.child(txt(line, 12.0, theme::muted()));
            }
        }
        body.into_any_element()
    }

    /// Models: the endpoint and the system prompt.
    /// Policy: the latest audit and the egress allowlist.
    fn section_policy(
        &self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let mut rows: Vec<AnyElement> = Vec::new();

        rows.push(self.plugins_section_header("policy-audit-header", "settings.policyAudit"));
        match self.state.policy_audit.as_ref() {
            Some(audit) => {
                let summary = tr_args(
                    lang,
                    "settings.policySummary",
                    &[
                        ("allows", audit.allows.total.to_string()),
                        ("denials", audit.denials_total.to_string()),
                    ],
                );
                rows.push(
                    txt(summary, 13.0, theme::text())
                        .mb(px(4.0))
                        .into_any_element(),
                );
                let counts = tr_args(
                    lang,
                    "settings.policyCounts",
                    &[
                        ("reads", audit.allows.reads.to_string()),
                        ("writes", audit.allows.writes.to_string()),
                        ("egress", audit.allows.egress.to_string()),
                        ("spawns", audit.allows.spawns.to_string()),
                    ],
                );
                rows.push(
                    txt(counts, 12.0, theme::muted())
                        .mb(px(4.0))
                        .into_any_element(),
                );
                rows.push(
                    txt(
                        format!(
                            "{}: {}",
                            tr(lang, "settings.policyBackend"),
                            audit.evaluator
                        ),
                        12.0,
                        theme::muted(),
                    )
                    .mb(px(8.0))
                    .into_any_element(),
                );
                if let Some(error) = &audit.error {
                    rows.push(
                        txt(error.clone(), 12.0, theme::error())
                            .mb(px(8.0))
                            .into_any_element(),
                    );
                }
                if audit.denials.is_empty() {
                    rows.push(
                        txt(tr(lang, "settings.policyNoDenials"), 12.0, theme::muted())
                            .mb(px(8.0))
                            .into_any_element(),
                    );
                } else {
                    for entry in audit.denials.iter().rev().take(8) {
                        let head = format!(
                            "{} · {} · {}{}",
                            entry.rule.as_deref().unwrap_or("-"),
                            entry.tool,
                            entry.target,
                            if entry.advisory {
                                format!(" · {}", tr(lang, "settings.policyAdvisoryTag"))
                            } else {
                                String::new()
                            }
                        );
                        let ink = if entry.advisory {
                            theme::warn()
                        } else {
                            theme::text()
                        };
                        let mut row = div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .py(px(4.0))
                            .child(txt(head, 12.0, ink));
                        if let Some(reason) = &entry.reason {
                            row = row.child(txt(reason.clone(), 11.0, theme::muted()));
                        }
                        rows.push(row.into_any_element());
                    }
                }
            }
            None => rows.push(
                txt(tr(lang, "settings.policyNoAudit"), 12.0, theme::muted())
                    .mb(px(8.0))
                    .into_any_element(),
            ),
        }

        let refresh = div()
            .id("policy-refresh")
            .debug_selector(|| "policy-refresh".to_string())
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(5.0))
            .border_1()
            .border_color(rgb(theme::border()))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(txt(tr(lang, "settings.policyRefresh"), 12.0, theme::text()))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.state.refresh_policy_audit();
                cx.notify();
            }));
        let clear = div()
            .id("policy-clear")
            .debug_selector(|| "policy-clear".to_string())
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(5.0))
            .border_1()
            .border_color(rgb(theme::border()))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(txt(tr(lang, "settings.policyClear"), 12.0, theme::text()))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.state.clear_policy_audit();
                cx.notify();
            }));
        rows.push(
            div()
                .flex()
                .gap(px(8.0))
                .mb(px(18.0))
                .child(refresh)
                .child(clear)
                .into_any_element(),
        );

        rows.push(
            self.plugins_section_header("policy-allowlist-header", "settings.policyAllowlist"),
        );
        rows.push(
            txt(
                tr(lang, "settings.policyAllowlistHint"),
                12.0,
                theme::muted(),
            )
            .mb(px(6.0))
            .into_any_element(),
        );
        if self.state.egress_allowlist.is_empty() {
            let exists = self.state.egress_allowlist_file_exists();
            rows.push(
                txt(
                    if exists {
                        tr(lang, "settings.policyAllowlistFileEmpty")
                    } else {
                        tr(lang, "settings.policyAllowlistNoFile")
                    },
                    12.0,
                    theme::muted(),
                )
                .mb(px(6.0))
                .into_any_element(),
            );
        } else {
            for entry in &self.state.egress_allowlist {
                let value = entry.clone();
                let removed = entry.clone();
                rows.push(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .py(px(3.0))
                        .child(txt(value, 12.0, theme::text()))
                        .child(
                            div()
                                .id(SharedString::from(format!("policy-remove-{removed}")))
                                .debug_selector({
                                    let removed = removed.clone();
                                    move || format!("policy-remove-{removed}")
                                })
                                .cursor_pointer()
                                .rounded(px(4.0))
                                .hover(|style| style.bg(rgb(theme::hover())))
                                .child(icon(IconName::Trash, 12.0, theme::faint()))
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    if let Err(error) = this.state.remove_egress_allowlist(&removed)
                                    {
                                        this.state.notice(error);
                                    }
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                );
            }
        }

        let add = div()
            .id("policy-add")
            .debug_selector(|| "policy-add".to_string())
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(5.0))
            .border_1()
            .border_color(rgb(theme::border()))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(txt(tr(lang, "settings.policyAdd"), 12.0, theme::text()))
            .on_click(cx.listener(|this, _event, window, cx| {
                let value = this.policy_entry.read(cx).value().to_string();
                match this.state.add_egress_allowlist(&value) {
                    Ok(()) => {
                        this.policy_entry
                            .update(cx, |state, cx| state.set_value("", window, cx));
                    }
                    Err(error) => this.state.notice(error),
                }
                cx.notify();
            }));
        rows.push(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .mt(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .child(Input::new(&self.policy_entry).appearance(false)),
                )
                .child(add)
                .into_any_element(),
        );

        let file_exists = self.state.egress_allowlist_file_exists();
        let mut file_actions = div().flex().items_center().gap(px(8.0)).mt(px(8.0));
        if !file_exists {
            file_actions = file_actions.child(
                div()
                    .id("policy-create-starter")
                    .debug_selector(|| "policy-create-starter".to_string())
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .child(txt(
                        tr(lang, "settings.policyCreateStarter"),
                        12.0,
                        theme::text(),
                    ))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        match this.state.create_starter_egress_allowlist() {
                            Ok(()) => {
                                let lang = this.state.lang;
                                this.state
                                    .notice(tr(lang, "settings.policyStarterCreated").to_string());
                            }
                            Err(error) => this.state.notice(error),
                        }
                        cx.notify();
                    })),
            );
        }
        file_actions = file_actions.child(
            div()
                .id("policy-open-file")
                .debug_selector(|| "policy-open-file".to_string())
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(rgb(theme::border()))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme::hover())))
                .child(txt(
                    tr(lang, "settings.policyOpenFile"),
                    12.0,
                    theme::text(),
                ))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.open_egress_allowlist(cx);
                })),
        );
        rows.push(file_actions.into_any_element());

        // The compiled modules: the one surface where a reader can tell a
        // binary-shipped rule from their own, and see the trust gate's answer.
        rows.push(self.plugins_section_header("policy-modules-header", "settings.policyModules"));
        rows.push(
            txt(tr(lang, "settings.policyModulesHint"), 12.0, theme::muted())
                .mb(px(6.0))
                .into_any_element(),
        );
        match self.state.policy.as_ref() {
            Some(policy) => {
                for (index, module) in policy.modules().into_iter().enumerate() {
                    let head = policy_module_head(lang, &module);
                    let mut row = div()
                        .debug_selector(move || format!("policy-module-{index}"))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .py(px(4.0))
                        .child(txt(head, 12.0, theme::text()));
                    if !module.rule_ids.is_empty() {
                        row = row.child(txt(module.rule_ids.join(", "), 11.0, theme::faint()));
                    }
                    rows.push(row.into_any_element());
                }
            }
            None => rows.push(
                txt(
                    tr(lang, "settings.policyModulesEmpty"),
                    12.0,
                    theme::muted(),
                )
                .mb(px(8.0))
                .into_any_element(),
            ),
        }

        rows.push(
            self.plugins_section_header("policy-advisory-header", "settings.policyAdvisoryHeader"),
        );
        match self.state.policy_audit.as_ref() {
            Some(audit) if !audit.advisories.is_empty() => {
                rows.push(
                    txt(
                        tr_args(
                            lang,
                            "settings.policyAdvisoryHint",
                            &[("count", audit.advisories_total.to_string())],
                        ),
                        12.0,
                        theme::warn(),
                    )
                    .mb(px(6.0))
                    .into_any_element(),
                );
                for (index, entry) in audit.advisories.iter().rev().take(8).enumerate() {
                    let head = format!(
                        "{} · {} · {}",
                        entry.rule.as_deref().unwrap_or("-"),
                        entry.tool,
                        entry.target
                    );
                    let mut row = div()
                        .debug_selector(move || format!("policy-advisory-{index}"))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .py(px(4.0))
                        .child(txt(head, 12.0, theme::text()));
                    if let Some(reason) = &entry.reason {
                        row = row.child(txt(reason.clone(), 11.0, theme::muted()));
                    }
                    rows.push(row.into_any_element());
                }
            }
            _ => rows.push(
                txt(
                    tr(lang, "settings.policyAdvisoryNone"),
                    12.0,
                    theme::muted(),
                )
                .mb(px(8.0))
                .into_any_element(),
            ),
        }

        ("settings.policy", "settings.policyHint", rows)
    }

    /// Open the custom preset editor as a TOML buffer.
    fn open_preset_editor(&mut self, id: &str, window: &mut Window, cx: &mut Context<Shell>) {
        let preset = self
            .state
            .draft()
            .global
            .presets
            .get(id)
            .cloned()
            .unwrap_or_default();
        let text = preset.to_toml_template();
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(tr(self.state.lang, "settings.presetEditHint"))
        });
        set_textarea_value(&input, text, window, cx);
        self.preset_editor = Some(PresetEditor {
            id: id.to_string(),
            text: input,
        });
        self.preset_editor_error = None;
        // The editor sits below the grid; bring it into view when it opens.
        self.settings_scroll.scroll_to_bottom();
        cx.notify();
    }

    /// Parse the TOML buffer and put the edited preset back into the draft.
    fn save_preset_editor(&mut self, window: &mut Window, cx: &mut Context<Shell>) {
        let Some(editor) = &self.preset_editor else {
            return;
        };
        let id = editor.id.clone();
        let text = editor.text.read(cx).value().to_string();
        #[derive(serde::Deserialize)]
        struct PresetFile {
            preset: crate::settings::global::Preset,
        }
        match toml::from_str::<PresetFile>(&text) {
            Ok(file) => {
                if let Err(error) =
                    crate::settings::global::GlobalSettings::validate_preset(&id, &file.preset)
                {
                    self.preset_editor_error = Some(error.to_string());
                    cx.notify();
                    return;
                }
                if self.state.commit_preset(&id, file.preset) {
                    cx.notify();
                    return;
                }
                self.preset_editor = None;
                self.preset_editor_error = None;
                self.preset_details = None;
                self.state
                    .notice(tr(self.state.lang, "settings.presetSaved").to_string());
                cx.notify();
            }
            Err(error) => {
                self.preset_editor_error = Some(error.to_string());
                cx.notify();
            }
        }
        let _ = window;
    }

    /// Remove a custom preset from the draft and clear any reference to it.
    fn delete_preset(&mut self, id: &str, cx: &mut Context<Shell>) {
        self.state.draft_mut().global.presets.remove(id);
        if self.state.draft().global.default_preset == id {
            self.state.draft_mut().global.default_preset.clear();
        }
        if let Some(session) = self.state.active_id.clone()
            && self.state.active_session_preset().as_deref() == Some(id)
        {
            self.state.select_session_preset(&session, "");
        }
        self.preset_editor = None;
        self.preset_editor_error = None;
        self.preset_details = None;
        self.state
            .notice(tr(self.state.lang, "settings.presetDeleted").to_string());
        cx.notify();
    }

    /// Flip the master preset switch, opening the widening gate when it turns
    /// presets OFF.
    pub(crate) fn request_presets_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        if !on && let Some(pending) = self.state.presets_off_pending() {
            self.state.pending_preset = Some(pending);
            cx.notify();
            return;
        }
        self.set_presets_enabled(on, cx);
    }

    /// Commit the master preset switch and report a refused write.
    pub(crate) fn set_presets_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        match self.state.commit_presets_enabled(on) {
            Ok(()) => {
                if on {
                    let restored = self.state.effective().preset_id;
                    if !restored.is_empty() {
                        let mut text = tr_args(
                            lang,
                            "settings.presetsRestored",
                            &[("name", self.state.preset_label(&restored))],
                        );
                        // A turn that is already streaming was built with NO
                        // preset, so the restored one reaches only the next.
                        if let Some(id) = self.state.active_id.clone()
                            && self.state.is_streaming(&id)
                        {
                            text = format!("{text} {}", tr(lang, "settings.presetsNextTurn"));
                        }
                        self.state.notice(text);
                    }
                }
            }
            Err(error) => {
                self.state.notice(format!(
                    "{} {error}",
                    tr(lang, "settings.presetsSaveFailed")
                ));
            }
        }
        cx.notify();
    }

    /// Flip the master sandbox switch, opening the widening gate when it turns
    /// heel OFF.
    pub(crate) fn request_sandbox_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        if !on && let Some(pending) = self.state.sandbox_off_pending() {
            self.state.pending_preset = Some(pending);
            cx.notify();
            return;
        }
        self.set_sandbox_enabled(on, cx);
    }

    /// Commit the master sandbox switch and report a refused write.
    pub(crate) fn set_sandbox_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        match self.state.commit_sandbox_enabled(on) {
            Ok(()) => {
                let mut text = tr(
                    lang,
                    if on {
                        "settings.sandboxOnApplied"
                    } else {
                        "settings.sandboxOffApplied"
                    },
                );
                if let Some(id) = self.state.active_id.clone()
                    && self.state.is_streaming(&id)
                {
                    text = format!("{text} {}", tr(lang, "settings.presetsNextTurn"));
                }
                self.state.notice(text);
            }
            Err(error) => {
                self.state.notice(format!(
                    "{} {error}",
                    tr(lang, "settings.sandboxSaveFailed")
                ));
            }
        }
        cx.notify();
    }

    /// The heel master switch, at the TOP of the Agent presets pane.
    fn master_row<F>(
        &self,
        spec: MasterRow,
        title: String,
        consequence: String,
        action: F,
        cx: &mut Context<Shell>,
    ) -> AnyElement
    where
        F: Fn(&mut Shell, bool, &mut Context<Shell>) + 'static,
    {
        let row_selector = spec.row_selector;
        div()
            .debug_selector(move || row_selector.to_string())
            .mb(px(6.0))
            .px(px(14.0))
            .py(px(9.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .bg(rgb(theme::new_session_fill()))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .debug_selector(move || spec.row_selector.replace("-row", "-text"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        txt(title, 13.0, theme::text())
                            .debug_selector(move || spec.title_selector.to_string())
                            .font_weight(FontWeight::SEMIBOLD)
                            .flex_none(),
                    )
                    .child(
                        txt(consequence, 11.0, theme::faint())
                            .debug_selector(move || spec.consequence_selector.to_string())
                            .min_w_0()
                            .truncate(),
                    ),
            )
            .child(self.switch(spec.switch_id, spec.on, true, action, cx))
            .into_any_element()
    }

    fn sandbox_master_row(&self, on: bool, cx: &mut Context<Shell>) -> AnyElement {
        let lang = self.state.lang;
        let consequence = if on {
            tr(lang, "settings.sandboxEnabledConsequence")
        } else {
            tr(lang, "settings.sandboxOffConsequence")
        };
        self.master_row(
            MasterRow {
                row_selector: "sandbox-master-row",
                title_selector: "sandbox-master-title",
                consequence_selector: "sandbox-master-consequence",
                switch_id: "sandbox-enabled",
                on,
            },
            tr(lang, "settings.sandboxEnabledTitle"),
            consequence,
            sandbox_enabled_action,
            cx,
        )
    }

    /// General's pointer to the ONE sandbox switch, which lives in Agent presets.
    fn sandbox_pointer_row(&self, on: bool, cx: &mut Context<Shell>) -> AnyElement {
        let lang = self.state.lang;
        let text = tr(
            lang,
            if on {
                "settings.sandboxPointerOn"
            } else {
                "settings.sandboxPointerOff"
            },
        );
        hairline_bottom(
            div()
                .debug_selector(|| "sandbox-pointer".to_string())
                .id("sandbox-pointer")
                .py(px(12.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .border_color(rgb(theme::border_soft()))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme::hover())))
                .child(txt(text, 13.0, theme::muted()).flex_1().min_w_0())
                .child(icon(IconName::ChevronRight, 12.0, theme::faint()))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.state.settings_section = section_index("agent-presets").unwrap_or(12);
                    cx.notify();
                })),
        )
        .into_any_element()
    }

    /// The Apply presets consequence, derived from the sandbox master state.
    pub(crate) fn presets_apply_consequence(lang: Lang, sandbox_on: bool) -> String {
        tr(
            lang,
            if sandbox_on {
                "settings.presetsEnabledConsequence"
            } else {
                "settings.presetsEnabledConsequenceNoSandbox"
            },
        )
    }

    /// The master preset switch, below the heel switch.
    fn presets_enabled_row(&self, on: bool, cx: &mut Context<Shell>) -> AnyElement {
        let lang = self.state.lang;
        let sandbox_on = self.state.settings.global.general.sandbox_active();
        let consequence = if on {
            Self::presets_apply_consequence(lang, sandbox_on)
        } else {
            tr(lang, "settings.presetsOffConsequence")
        };
        let consequence_selector = if sandbox_on {
            "presets-consequence-sandbox"
        } else {
            "presets-consequence-no-sandbox"
        };
        self.master_row(
            MasterRow {
                row_selector: "presets-master-row",
                title_selector: "presets-master-title",
                consequence_selector,
                switch_id: "presets-enabled",
                on,
            },
            tr(lang, "settings.presetsEnabledTitle"),
            consequence,
            presets_enabled_action,
            cx,
        )
    }

    /// Agent presets: the declarative agent a preset file names.
    fn section_agent_presets(
        &self,
        cx: &mut Context<Shell>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let draft = self.state.draft();
        let presets_on = draft.global.general.presets_active();
        let active = draft.global.default_preset.clone();
        let chat = self.state.active_session_preset();
        let has_chat = self.state.active_id.is_some();
        let session_permission = draft.workspace.agent.permission.clone();
        let workspace_reach =
            crate::preset_catalogue::workspace_reach(self.state.policy.as_deref());
        let sandbox_on = self.state.settings.global.general.sandbox_active();
        let mut rows: Vec<AnyElement> = Vec::new();
        if self.preset_editor.is_none() {
            let ink = theme::accent_ink();
            rows.push(
                div()
                    .w_full()
                    .mb(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        txt(tr(lang, "settings.presetToolbar"), 11.5, theme::muted())
                            .font_weight(FontWeight::MEDIUM)
                            .flex_1(),
                    )
                    .child(
                        div()
                            .debug_selector(|| "preset-add-custom".to_string())
                            .id("preset-add-custom")
                            .h(px(32.0))
                            .px(px(14.0))
                            .rounded(px(9.0))
                            .bg(rgb(theme::accent()))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .hover(|style| style.opacity(0.9))
                            .child(icon(IconName::Plus, 13.0, ink))
                            .child(
                                txt(tr(lang, "settings.presetNew"), 12.0, ink)
                                    .font_weight(FontWeight::MEDIUM),
                            )
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                let id = this.state.add_custom_preset();
                                this.preset_details = Some(id);
                                this.state.notice(
                                    tr(this.state.lang, "settings.presetAdded").to_string(),
                                );
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        rows.push(self.sandbox_master_row(sandbox_on, cx));
        rows.push(self.presets_enabled_row(presets_on, cx));
        rows.push(
            txt(tr(lang, "settings.presetScopeHint"), 12.0, theme::muted())
                .mb(px(10.0))
                .into_any_element(),
        );

        let no_in_chat = chat.is_none() && has_chat;
        let default_inert = !presets_on;
        // The default row's own Use control follows the same rule: the master
        // switch first, then "already in this chat", then the action.
        let default_use_label = if default_inert {
            tr(lang, "settings.presetsOffAction")
        } else if no_in_chat {
            tr(lang, "settings.presetInUse")
        } else {
            tr(lang, "settings.presetUseInChat")
        };
        let default_use_enabled = !default_inert && !no_in_chat;
        let default_named = active.trim().to_string();
        let default_hint = if default_named.is_empty() {
            tr(lang, "settings.presetDefaultHint").to_string()
        } else {
            let display = draft
                .global
                .preset(&default_named)
                .and_then(|preset| preset.name.clone())
                .unwrap_or_else(|| match default_named.as_str() {
                    "standard" => tr(lang, "settings.presetStandard").to_string(),
                    "federation" | "ptc" => tr(lang, "settings.presetFederation").to_string(),
                    "creator" => tr(lang, "settings.presetCreator").to_string(),
                    "read-only" => tr(lang, "settings.presetReadOnly").to_string(),
                    other => other.to_string(),
                });
            tr_args(lang, "settings.presetDefaultSet", &[("name", display)])
        };
        rows.push(
            div()
                .debug_selector(|| "preset-default".to_string())
                .id("preset-default")
                .mb(px(10.0))
                .p(px(10.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .when(default_inert, |row| row.opacity(0.55))
                .when(!default_inert, |row| {
                    row.cursor_pointer()
                        .hover(|style| style.bg(rgb(theme::hover())))
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.state.select_preset("");
                            cx.notify();
                        }))
                })
                .child(
                    div()
                        .flex_col()
                        .gap(px(1.0))
                        .child(
                            txt(tr(lang, "settings.presetDefault"), 12.0, theme::text())
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .child(txt(default_hint, 11.0, theme::muted())),
                )
                .child(
                    div()
                        .debug_selector(|| "preset-use-default".to_string())
                        .id("preset-use-default")
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .child(txt(default_use_label, 11.0, theme::muted()))
                        .when(default_use_enabled, |control| {
                            control
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(theme::hover())))
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    if let Some(session) = this.state.active_id.clone() {
                                        this.state.select_session_preset(&session, "");
                                    }
                                    cx.stop_propagation();
                                    cx.notify();
                                }))
                        }),
                )
                .into_any_element(),
        );

        let mut cards: Vec<(usize, bool, AnyElement)> = Vec::new();
        // The ONE roster read: the catalogue walks the same settings tree the
        // build does, so a card cannot describe a preset the build would not.
        for (index, entry) in crate::preset_catalogue::catalogue(&draft.global)
            .into_iter()
            .enumerate()
        {
            let name = entry.id.clone();
            let preset = entry.preset.clone();
            let builtin = entry.builtin;
            let display = preset.name.clone().unwrap_or_else(|| match name.as_str() {
                "standard" => tr(lang, "settings.presetStandard").to_string(),
                "federation" | "ptc" => tr(lang, "settings.presetFederation").to_string(),
                "creator" => tr(lang, "settings.presetCreator").to_string(),
                "read-only" => tr(lang, "settings.presetReadOnly").to_string(),
                _ => name.clone(),
            });
            let description = preset
                .description
                .clone()
                .unwrap_or_else(|| match name.as_str() {
                    "standard" => tr(lang, "settings.presetStandardHint").to_string(),
                    "federation" | "ptc" => tr(lang, "settings.presetFederationHint").to_string(),
                    "creator" => tr(lang, "settings.presetCreatorHint").to_string(),
                    "read-only" => tr(lang, "settings.presetReadOnlyHint").to_string(),
                    _ => tr(lang, "settings.presetCustomHint").to_string(),
                });
            let resolved = crate::preset_catalogue::ResolvedPresetScope::from_catalogue(
                &entry,
                &session_permission,
                &workspace_reach,
            );
            let data = PresetCardData {
                id: name.clone(),
                display,
                description,
                plugins: preset.plugins,
                builtin,
                level: entry.level,
                session_permission: session_permission.clone(),
                resolved,
                permission: entry.permission,
                sandbox: entry.sandbox,
                sandbox_widens: draft.preset_sandbox_widens(&name),
                sandbox_on: draft.global.general.sandbox_active(),
                egress: entry.egress,
                parallel_tool_calls: preset.parallel_tool_calls,
                mcp_tools: preset.mcp_tools,
                builtin_policy: preset.builtin_policy,
                blocked: entry.policy_mode == crate::settings::global::PolicyMode::Required
                    && preset.policy.is_some()
                    && !preset.trusted,
                policy_mode: entry.policy_mode,
                tools: preset.tools,
                skills: preset.skills,
                mcps: preset.mcps,
                extensions: preset.extensions,
                system_prompt: preset.system_prompt,
                has_policy: preset.policy.is_some(),
                trusted: preset.trusted,
                is_default: name == active,
                in_chat: chat.as_deref() == Some(name.as_str()),
                has_chat,
                presets_on,
                details_open: self.preset_details.as_deref() == Some(name.as_str()),
                advanced_open: self.preset_advanced.as_deref() == Some(name.as_str()),
                slot: index.to_string(),
            };
            cards.push((index, builtin, self.preset_card(data, cx)));
        }
        let (builtins, customs): (Vec<_>, Vec<_>) =
            cards.into_iter().partition(|(_, builtin, _)| *builtin);
        let builtin_cards: Vec<AnyElement> =
            builtins.into_iter().map(|(_, _, card)| card).collect();
        let custom_cards: Vec<AnyElement> = customs.into_iter().map(|(_, _, card)| card).collect();
        let grid = |cards: Vec<AnyElement>| -> AnyElement {
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_stretch()
                .gap(px(12.0))
                .children(cards)
                .into_any_element()
        };
        rows.push(
            txt(
                tr(lang, "settings.presetBuiltInSection"),
                11.0,
                theme::muted(),
            )
            .font_weight(FontWeight::SEMIBOLD)
            .mb(px(6.0))
            .into_any_element(),
        );
        rows.push(grid(builtin_cards));
        rows.push(
            txt(
                tr(lang, "settings.presetCustomSection"),
                11.0,
                theme::muted(),
            )
            .font_weight(FontWeight::SEMIBOLD)
            .mt(px(18.0))
            .mb(px(6.0))
            .into_any_element(),
        );
        rows.push(grid(custom_cards));
        if let Some(editor) = &self.preset_editor {
            let editor_id = editor.id.clone();
            let editor_input = editor.text.clone();
            let error = self.preset_editor_error.clone();
            let delete_id = editor_id.clone();
            let block = div()
                .debug_selector(|| "preset-editor".to_string())
                .id("preset-editor")
                .w_full()
                .mt(px(12.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(rgb(theme::border()))
                .bg(rgb(theme::new_session_fill()))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(14.0))
                        .pt(px(12.0))
                        .pb(px(8.0))
                        .child(
                            div()
                                .flex_col()
                                .gap(px(2.0))
                                .min_w_0()
                                .child(
                                    txt(tr(lang, "settings.presetEditTitle"), 14.0, theme::text())
                                        .font_weight(FontWeight::MEDIUM),
                                )
                                .child(
                                    txt(editor_id.clone(), 11.0, theme::faint())
                                        .font_family(theme::code_font()),
                                ),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(5.0))
                                .border_1()
                                .border_color(rgb(theme::border_soft()))
                                .child(
                                    txt("TOML", 9.0, theme::muted())
                                        .font_family(theme::code_font()),
                                ),
                        )
                        .child(
                            div()
                                .debug_selector(|| "preset-editor-delete".to_string())
                                .id("preset-editor-delete")
                                .h(px(26.0))
                                .px(px(8.0))
                                .rounded(px(7.0))
                                .flex()
                                .items_center()
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(theme::hover())))
                                .child(txt(tr(lang, "settings.presetDelete"), 11.0, theme::error()))
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.delete_preset(&delete_id, cx);
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    txt(tr(lang, "settings.presetEditHint"), 11.0, theme::muted())
                        .px(px(14.0))
                        .pb(px(10.0)),
                )
                .child(
                    div().px(px(14.0)).child(
                        div()
                            .w_full()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(rgb(theme::border_soft()))
                            .bg(rgb(theme::page()))
                            .overflow_hidden()
                            .child(
                                Textarea::new(&editor_input)
                                    .appearance(false)
                                    .font_family(theme::code_font())
                                    .text_size(px(12.0))
                                    .h(px(300.0)),
                            ),
                    ),
                )
                .child(
                    div()
                        .mt(px(10.0))
                        .px(px(14.0))
                        .py(px(10.0))
                        .border_t_1()
                        .border_color(rgb(theme::border_soft()))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().flex_1().min_w_0().children(error.map(|error| {
                            txt(
                                format!("{}: {error}", tr(lang, "settings.presetInvalid")),
                                11.0,
                                theme::error(),
                            )
                            .into_any_element()
                        })))
                        .child(
                            div()
                                .debug_selector(|| "preset-editor-cancel".to_string())
                                .id("preset-editor-cancel")
                                .px(px(10.0))
                                .py(px(5.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(theme::hover())))
                                .child(txt(tr(lang, "settings.presetCancel"), 12.0, theme::muted()))
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.preset_editor = None;
                                    this.preset_editor_error = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .debug_selector(|| "preset-editor-save".to_string())
                                .id("preset-editor-save")
                                .px(px(12.0))
                                .py(px(5.0))
                                .rounded(px(8.0))
                                .bg(rgb(theme::solid_fill()))
                                .cursor_pointer()
                                .hover(|style| style.opacity(0.9))
                                .child(txt(
                                    tr(lang, "settings.presetSave"),
                                    12.0,
                                    theme::solid_ink(),
                                ))
                                .on_click(cx.listener(|this, _event, window, cx| {
                                    this.save_preset_editor(window, cx);
                                })),
                        ),
                );
            rows.truncate(2);
            rows.push(block.into_any_element());
        }

        ("settings.agent-presets", "settings.agentPresetsHint", rows)
    }

    /// One DSH-shaped preset card: name, built-in/status tags, description and
    /// a footer with Mode details, trust and Use in this chat.
    fn preset_card(&self, data: PresetCardData, cx: &mut Context<Shell>) -> AnyElement {
        let lang = self.state.lang;
        let PresetCardData {
            id,
            display,
            description,
            plugins,
            builtin,
            level,
            session_permission,
            resolved,
            permission,
            sandbox,
            sandbox_widens,
            sandbox_on,
            egress,
            parallel_tool_calls,
            mcp_tools,
            builtin_policy,
            policy_mode,
            blocked,
            tools,
            skills,
            mcps,
            extensions,
            system_prompt,
            has_policy,
            trusted,
            is_default,
            in_chat,
            has_chat,
            presets_on,
            details_open,
            advanced_open,
            slot,
        } = data;
        if id.is_empty() {
            return div().into_any_element();
        }
        let selector = format!("preset-{slot}");
        let debug_selector = selector.clone();
        let pick_default = id.clone();
        let edge = if is_default || in_chat {
            theme::accent()
        } else {
            theme::border_soft()
        };
        let badge = |label: String, color: u32| -> AnyElement {
            div()
                .px(px(7.0))
                .py(px(2.0))
                .rounded(px(999.0))
                .border_1()
                .border_color(rgb(color))
                .child(txt(label, 10.0, color))
                .into_any_element()
        };
        let solid = |label: String, bg: u32, fg: u32| -> AnyElement {
            div()
                .px(px(8.0))
                .py(px(2.0))
                .rounded(px(999.0))
                .bg(rgb(bg))
                .child(txt(label, 10.0, fg))
                .into_any_element()
        };
        // The grade is a NUMBER and a NAME, so the card, the catalogue and the
        // risk dialog cannot describe the same preset differently.
        let grade_label = |level: u8| -> &'static str {
            match level {
                0 => "settings.presetGrade0",
                1 => "settings.presetGrade1",
                2 => "settings.presetGrade2",
                3 => "settings.presetGrade3",
                _ => "settings.presetGrade4",
            }
        };
        let grade_color = |level: u8| -> u32 {
            match level {
                3 | 4 => theme::warn(),
                2 => theme::success(),
                _ => theme::muted(),
            }
        };
        let permission_resolution = crate::settings::resolve::PermissionResolution::resolve(
            &session_permission,
            permission.as_deref(),
        );
        let sandbox_resolution = crate::settings::resolve::SandboxResolution::resolve(
            sandbox_on,
            sandbox,
            permission.as_deref(),
            &resolved.permission,
        );
        let grade_name = tr(lang, grade_label(level));
        let mode_line = super::permission::card_mode_line(
            lang,
            &grade_name,
            &permission_resolution,
            &sandbox_resolution,
        );
        let permission_text = match permission.as_deref() {
            Some(ceiling) if ceiling != resolved.permission => format!(
                "{} · {}: {}",
                super::permission::Mode::from_permission(&resolved.permission).label(lang),
                tr(lang, "settings.presetCeiling"),
                super::permission::Mode::from_permission(ceiling).label(lang)
            ),
            _ => super::permission::Mode::from_permission(&resolved.permission).label(lang),
        };
        let scope_value = |reach: &crate::preset_catalogue::ScopeReach| match reach {
            crate::preset_catalogue::ScopeReach::Workspace => {
                tr(lang, "settings.presetAllPaths").to_string()
            }
            crate::preset_catalogue::ScopeReach::None => {
                tr(lang, "settings.presetNone").to_string()
            }
            crate::preset_catalogue::ScopeReach::Entries(items) => items.join(", "),
        };
        let egress_text = resolved_egress_text(&resolved.egress, lang);
        let sandbox_overridden = sandbox_resolution.overrides_preset();
        let sandbox_text = preset_sandbox_text(sandbox, sandbox_widens, sandbox_overridden, lang);
        let sandbox_ink = if sandbox_widens {
            theme::error()
        } else if sandbox_overridden {
            theme::warn()
        } else {
            theme::muted()
        };
        let sandbox_body = sandbox_widens || sandbox_overridden;
        let sandbox_slot = slot.clone();

        let header = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                txt(display, 16.0, theme::text())
                    .font_weight(FontWeight::SEMIBOLD)
                    .min_w_0()
                    .truncate(),
            )
            .when(builtin, |row| {
                row.child(badge(
                    tr(lang, "settings.presetBuiltIn").to_string(),
                    theme::muted(),
                ))
            })
            .when(is_default, |row| {
                row.child(solid(
                    tr(lang, "settings.presetDefaultBadge").to_string(),
                    theme::text(),
                    theme::page(),
                ))
            })
            .when(in_chat && has_chat, |row| {
                row.child(solid(
                    tr(lang, "settings.presetInUse").to_string(),
                    theme::accent(),
                    theme::page(),
                ))
            })
            .child(div().flex_1())
            .child({
                let level_slot = slot.clone();
                div()
                    .debug_selector(move || format!("preset-level-{level_slot}"))
                    .child(txt(format!("L{level}"), 10.0, grade_color(level)))
            })
            .child(txt(id.clone(), 11.0, theme::faint()));

        let mut footer = div()
            .flex()
            .items_center()
            .gap(px(14.0))
            .mt(px(14.0))
            .pt(px(10.0))
            .border_t_1()
            .border_color(rgb(theme::border_soft()));
        let toggle = id.clone();
        let details_slot = slot.clone();
        footer = footer.child(
            div()
                .debug_selector(move || format!("preset-details-{details_slot}"))
                .id(SharedString::from(format!("preset-details-{slot}")))
                .cursor_pointer()
                .child(txt(
                    tr(lang, "settings.presetModeDetails"),
                    11.0,
                    theme::muted(),
                ))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    if this.preset_details.as_deref() == Some(&toggle) {
                        this.preset_details = None;
                        this.preset_advanced = None;
                    } else {
                        this.preset_details = Some(toggle.clone());
                        // Mode details always opens with Advanced collapsed.
                        this.preset_advanced = None;
                    }
                    cx.stop_propagation();
                    cx.notify();
                })),
        );
        if details_open {
            let advanced_toggle = id.clone();
            let advanced_slot = slot.clone();
            let advanced_open_now = advanced_open;
            footer = footer.child(
                div()
                    .debug_selector(move || format!("preset-advanced-{advanced_slot}"))
                    .id(SharedString::from(format!("preset-advanced-{slot}")))
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.8))
                    .child(if advanced_open_now {
                        icon(IconName::ChevronDown, 11.0, theme::faint())
                    } else {
                        icon(IconName::ChevronRight, 11.0, theme::faint())
                    })
                    .child(txt(
                        tr(lang, "settings.presetAdvanced"),
                        11.0,
                        if advanced_open_now {
                            theme::text()
                        } else {
                            theme::muted()
                        },
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.preset_advanced =
                            if this.preset_advanced.as_deref() == Some(&advanced_toggle) {
                                None
                            } else {
                                Some(advanced_toggle.clone())
                            };
                        cx.stop_propagation();
                        cx.notify();
                    })),
            );
        }
        if has_policy {
            let toggle = id.clone();
            let trusted_now = trusted;
            let trust_slot = slot.clone();
            let label = if trusted {
                tr(lang, "settings.presetPolicyTrusted").to_string()
            } else {
                tr(lang, "settings.presetPolicyUntrusted").to_string()
            };
            let ink = if trusted {
                theme::success()
            } else {
                theme::muted()
            };
            let trust_edge = if trusted {
                theme::success()
            } else {
                theme::border()
            };
            footer = footer.child(
                div()
                    .debug_selector(move || format!("preset-trust-{trust_slot}"))
                    .id(SharedString::from(format!("preset-trust-{slot}")))
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(rgb(trust_edge))
                    .cursor_pointer()
                    .child(txt(label, 10.0, ink))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.state.set_preset_trusted(&toggle, !trusted_now);
                        cx.stop_propagation();
                        cx.notify();
                    })),
            );
        }
        if has_chat {
            let picked = id.clone();
            let use_slot = slot.clone();
            let (label, usable) =
                preset_use_action(lang, in_chat, blocked, sandbox_widens, presets_on);
            let ink = if usable {
                theme::accent()
            } else {
                theme::muted()
            };
            let mut use_link = div()
                .debug_selector(move || format!("preset-use-{use_slot}"))
                .id(SharedString::from(format!("preset-use-{slot}")))
                .child(txt(label, 11.0, ink));
            if !usable {
                use_link = use_link
                    .cursor_default()
                    .on_click(cx.listener(|_this, _event, _window, cx| cx.stop_propagation()));
            } else {
                use_link = use_link
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.8))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if let Some(session) = this.state.active_id.clone() {
                            this.state.select_session_preset(&session, &picked);
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }));
            }
            footer = footer.child(use_link);
        }
        if !builtin {
            let edit_id = id.clone();
            let edit_slot = slot.clone();
            footer = footer.child(
                div()
                    .debug_selector(move || format!("preset-edit-{edit_slot}"))
                    .id(SharedString::from(format!("preset-edit-{slot}")))
                    .cursor_pointer()
                    .child(txt(tr(lang, "settings.presetEdit"), 11.0, theme::accent()))
                    .on_click(cx.listener(move |this, _event, window, cx| {
                        this.open_preset_editor(&edit_id, window, cx);
                        cx.stop_propagation();
                        cx.notify();
                    })),
            );
            let delete_id = id.clone();
            let delete_slot = slot.clone();
            footer = footer.child(
                div()
                    .debug_selector(move || format!("preset-delete-{delete_slot}"))
                    .id(SharedString::from(format!("preset-delete-{slot}")))
                    .cursor_pointer()
                    .child(txt(tr(lang, "settings.presetDelete"), 11.0, theme::error()))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.delete_preset(&delete_id, cx);
                        cx.stop_propagation();
                        cx.notify();
                    })),
            );
        }
        footer = footer
            .child(div().flex_1())
            .child(icon(IconName::FileText, 14.0, theme::faint()));

        let mut card = div()
            .debug_selector(move || debug_selector.clone())
            .id(SharedString::from(selector))
            .w(px(330.0))
            .flex_grow(1.0)
            .min_w(px(250.0))
            .p(px(16.0))
            .rounded(px(14.0))
            .border_1()
            .border_color(rgb(edge))
            .when(is_default, |element| element.bg(rgb(theme::selected_row())))
            .when(!presets_on, |element| element.opacity(0.55))
            .when(presets_on, |element| {
                element
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.state.select_preset(&pick_default);
                        cx.notify();
                    }))
            })
            .child(header)
            .child({
                let mode_slot = slot.clone();
                let effective = super::permission::Mode::from_permission(&resolved.permission);
                txt(mode_line, 12.5, theme::muted())
                    .mt(px(10.0))
                    .h(px(20.0))
                    .line_height(px(20.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .debug_selector(move || {
                        format!("preset-mode-{mode_slot}-{}", effective.value())
                    })
            })
            .when(sandbox_body, |card| {
                card.child(
                    txt(sandbox_text.clone(), 11.0, sandbox_ink)
                        .mt(px(6.0))
                        .debug_selector(move || format!("preset-sandbox-{sandbox_slot}")),
                )
            })
            .child(footer);

        if details_open {
            let value =
                |list: &Option<Vec<String>>, all: &'static str, none: &'static str| match list {
                    Some(items) if items.is_empty() => tr(lang, none).to_string(),
                    Some(items) => items.join(", "),
                    None => tr(lang, all).to_string(),
                };
            let row = |label: String, value: String| {
                div()
                    .flex()
                    .gap(px(8.0))
                    .py(px(2.0))
                    .child(txt(label, 11.0, theme::faint()).w(px(84.0)).flex_none())
                    .child(txt(value, 11.0, theme::text()).flex_1().min_w_0())
                    .into_any_element()
            };
            let mut policy_sources = vec!["builtin:baseline".to_string()];
            let scope_active = resolved.read != crate::preset_catalogue::ScopeReach::Workspace
                || resolved.write != crate::preset_catalogue::ScopeReach::Workspace
                || !resolved.deny.is_empty();
            if scope_active {
                policy_sources.push("builtin:preset-scope".to_string());
            }
            if egress.is_some() {
                policy_sources.push("builtin:preset-egress".to_string());
            }
            if permission.as_deref() == Some("read-only")
                && !builtin_policy
                    .iter()
                    .any(|id| crate::caps::canonical_builtin_policy_id(id) == "builtin:read-only")
            {
                policy_sources.push("builtin:preset-permission".to_string());
            }
            policy_sources.extend(
                builtin_policy
                    .iter()
                    .map(|id| crate::caps::canonical_builtin_policy_id(id).to_string()),
            );
            if has_policy {
                policy_sources.push(if trusted {
                    tr(lang, "settings.presetPolicyCustom").to_string()
                } else {
                    tr(lang, "settings.presetPolicyCustomUntrusted").to_string()
                });
            }
            let security_text = format!(
                "{}: {}",
                tr(lang, "settings.presetPolicySources"),
                policy_sources.join(", ")
            );
            let mcp_text = value(&mcps, "settings.presetAllMcps", "settings.presetNone");
            let mcp_text = match &mcp_tools {
                Some(items) if items.is_empty() => {
                    format!("{mcp_text} · tools: {}", tr(lang, "settings.presetNone"))
                }
                Some(items) => format!("{mcp_text} · tools: {}", items.join(", ")),
                None => mcp_text,
            };
            let persona = system_prompt
                .as_deref()
                .map(|prompt| {
                    prompt
                        .lines()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or("")
                        .chars()
                        .take(96)
                        .collect::<String>()
                })
                .filter(|prompt| !prompt.is_empty())
                .unwrap_or_else(|| tr(lang, "settings.presetWorkspacePrompt").to_string());
            let details_slot = slot.clone();
            let bundles_text = if plugins.is_empty() {
                tr(lang, "settings.presetNone").to_string()
            } else {
                plugins.join(", ")
            };
            let mut details = div()
                .debug_selector(move || format!("preset-config-{details_slot}"))
                .mt(px(12.0))
                .pt(px(8.0))
                .border_t_1()
                .border_color(rgb(theme::border_soft()))
                .flex()
                .flex_col()
                .gap(px(2.0));
            // The visible half of Mode details: the task bundle's prose, the
            // resolved access and the bundle list.
            details = details
                .child(
                    txt(description, 12.0, theme::faint())
                        .pb(px(2.0))
                        .line_height(px(18.0)),
                )
                .child(row(
                    tr(lang, "settings.presetAccessLabel").to_string(),
                    permission_text,
                ))
                .child(row(
                    tr(lang, "settings.presetBundlesLabel").to_string(),
                    bundles_text,
                ));
            if advanced_open {
                let advanced_body_slot = slot.clone();
                details = details.child(
                    div()
                        .debug_selector(move || {
                            format!("preset-advanced-body-{advanced_body_slot}")
                        })
                        .mt(px(2.0))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(row(
                            tr(lang, "settings.presetLevelLabel").to_string(),
                            format!("L{level} · {}", tr(lang, grade_label(level))),
                        ))
                        .child(row(
                            tr(lang, "settings.presetSandboxLabel").to_string(),
                            sandbox_text,
                        ))
                        .child(row(
                            tr(lang, "settings.presetPathsLabel").to_string(),
                            format!(
                                "{}: {} · {}: {} · {}: {}",
                                tr(lang, "settings.presetReadPath"),
                                scope_value(&resolved.read),
                                tr(lang, "settings.presetWritePath"),
                                scope_value(&resolved.write),
                                tr(lang, "settings.presetDenyPath"),
                                resolved.deny.join(", ")
                            ),
                        ))
                        .child(row(
                            tr(lang, "settings.presetNetworkLabel").to_string(),
                            format!(
                                "{} · {}: {}",
                                preset_network_text(&egress, None, lang),
                                tr(lang, "settings.presetEffective"),
                                egress_text
                            ),
                        ))
                        .child(row(
                            tr(lang, "settings.presetWebSearch").to_string(),
                            if resolved.web_search {
                                tr(lang, "settings.presetOn").to_string()
                            } else {
                                tr(lang, "settings.presetOff").to_string()
                            },
                        ))
                        .child(row(
                            tr(lang, "settings.presetPolicyModeLabel").to_string(),
                            match policy_mode {
                                crate::settings::global::PolicyMode::Required => {
                                    tr(lang, "settings.presetPolicyRequired").to_string()
                                }
                                crate::settings::global::PolicyMode::Advisory => {
                                    tr(lang, "settings.presetPolicyAdvisory").to_string()
                                }
                            },
                        ))
                        .child(row(
                            tr(lang, "settings.presetParallelLabel").to_string(),
                            match parallel_tool_calls {
                                Some(true) => tr(lang, "settings.presetOn").to_string(),
                                Some(false) => tr(lang, "settings.presetOff").to_string(),
                                None => tr(lang, "settings.presetInherit").to_string(),
                            },
                        ))
                        .child(row(
                            tr(lang, "settings.presetToolsLabel").to_string(),
                            value(&tools, "settings.presetAllTools", "settings.presetNone"),
                        ))
                        .child(row(
                            tr(lang, "settings.presetSkillsLabel").to_string(),
                            value(&skills, "settings.presetAllSkills", "settings.presetNone"),
                        ))
                        .child(row(
                            tr(lang, "settings.presetMcpsLabel").to_string(),
                            mcp_text,
                        ))
                        .child(row(
                            tr(lang, "settings.presetExtensionsLabel").to_string(),
                            value(
                                &extensions,
                                "settings.presetAllExtensions",
                                "settings.presetNone",
                            ),
                        ))
                        .child(row(
                            tr(lang, "settings.presetPersonaLabel").to_string(),
                            persona,
                        ))
                        .child(row(
                            tr(lang, "settings.presetSecurityLabel").to_string(),
                            security_text,
                        )),
                );
            }
            card = card.child(details);
        }

        card.into_any_element()
    }

    /// The Models pane, in the reference's own three parts.
    fn section_models(
        &self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let mut cards: Vec<AnyElement> = self
            .state
            .draft()
            .global
            .providers
            .iter()
            .enumerate()
            .map(|(index, (id, provider))| self.provider_card(id, provider, index, cx))
            .collect();
        cards.extend(
            self.state
                .draft()
                .global
                .plugin_providers
                .iter()
                .map(|(id, provider)| self.plugin_provider_card(id, provider)),
        );
        let listed = if cards.is_empty() {
            vec![self.model_empty_note(lang)]
        } else {
            cards
        };
        let mut rows: Vec<AnyElement> = Vec::with_capacity(listed.len() + 2);
        // The default first: it is the one choice that applies to every chat
        // that has not picked a model of its own.
        rows.push(self.default_model_row(cx));
        rows.extend(listed);
        rows.push(self.add_provider_block(cx));
        ("settings.models", "settings.modelsHint", rows)
    }

    /// The empty catalogue, drawn where the reference draws its `modelEmpty`.
    fn model_empty_note(&self, lang: Lang) -> AnyElement {
        hairline_all(
            div()
                .flex()
                .items_center()
                .justify_center()
                .py(px(12.0))
                .px(px(14.0))
                .rounded(px(10.0))
                .bg(rgb(theme::page()))
                .border_color(rgb(theme::border_soft()))
                .child(txt(lang.tr("settings.modelsEmpty"), 12.0, theme::faint())),
        )
        .into_any_element()
    }

    /// The machine-wide default model: what a session uses until it picks one.
    fn default_model_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let draft = self.state.draft();
        let current = draft.global.default_model.clone();
        let open = self.default_model_open;
        let query = self.default_model_query.read(cx).value().to_string();
        let active = current
            .as_ref()
            .map(|reference| reference.provider.as_str())
            .unwrap_or_default();
        let value = default_model_label(draft, lang);
        let control = Button::new(SharedString::from("default-model-control"))
            .ghost()
            .h(px(36.0))
            .px(px(14.0))
            .rounded(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .bg(rgb(theme::selected_row()))
            .cursor_pointer()
            .child(
                div()
                    .max_w(px(300.0))
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(txt(
                        value,
                        14.0,
                        if current.is_none() {
                            theme::muted()
                        } else {
                            theme::text()
                        },
                    )),
            )
            .child(icon(
                if open {
                    IconName::ChevronUp
                } else {
                    IconName::ChevronDown
                },
                12.0,
                theme::caption(),
            ))
            .on_click(cx.listener(|this, _event, window, cx| {
                this.default_model_open = !this.default_model_open;
                if !this.default_model_open {
                    this.default_model_query
                        .update(cx, |input, cx| input.set_value("", window, cx));
                }
                cx.notify();
            }));

        let mut row = div().py(px(16.0)).flex().flex_col().gap(px(10.0)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .gap(px(4.0))
                        .min_w_0()
                        .pr(px(48.0))
                        .child(txt(lang.tr("settings.defaultModel"), 14.0, theme::text()))
                        .child(txt(
                            lang.tr("settings.defaultModelHint"),
                            12.0,
                            theme::faint(),
                        )),
                )
                .child(
                    div()
                        .debug_selector(|| "default-model-control".to_string())
                        .child(control),
                ),
        );

        if open {
            let groups = default_model_matches(draft, &query, active);
            let mut options = div()
                .id("default-model-options")
                .flex()
                .flex_col()
                .gap(px(2.0))
                .max_h(px(280.0))
                .overflow_y_scroll();
            // The escape hatch stays first and is never filtered: clearing a
            // default is not a search result.
            let none_label = lang.tr("settings.defaultModelNone").to_string();
            let none_checked = current.is_none();
            let mut none_row = div()
                .id("default-model-none")
                .debug_selector(|| "default-model-none".to_string())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .min_h(px(30.0))
                .px(px(8.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme::hover())))
                .child(txt(
                    none_label,
                    12.0,
                    if none_checked {
                        theme::text()
                    } else {
                        theme::muted()
                    },
                ));
            if none_checked {
                none_row = none_row.child(txt("✓", 12.0, theme::accent()));
            }
            options = options.child(none_row.on_click(cx.listener(|this, _, window, cx| {
                this.state.set_default_model(None);
                this.default_model_open = false;
                this.default_model_query
                    .update(cx, |input, cx| input.set_value("", window, cx));
                cx.notify();
            })));
            let mut index = 0usize;
            for group in &groups {
                options = options.child(
                    txt(group.heading.clone(), 11.0, theme::faint())
                        .px(px(8.0))
                        .py(px(4.0)),
                );
                for (label, reference, checked) in &group.rows {
                    let picked = reference.clone();
                    let selector = format!("default-model-option-{index}");
                    let mut option = div()
                        .id(SharedString::from(selector.clone()))
                        .debug_selector(move || selector.clone())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .min_h(px(30.0))
                        .px(px(8.0))
                        .rounded(px(8.0))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme::hover())))
                        .child(txt(
                            label.clone(),
                            12.0,
                            if *checked {
                                theme::text()
                            } else {
                                theme::muted()
                            },
                        ));
                    if *checked {
                        option = option.child(txt("✓", 12.0, theme::accent()));
                    }
                    options =
                        options.child(option.on_click(cx.listener(move |this, _, window, cx| {
                            this.state.set_default_model(Some(picked.clone()));
                            this.default_model_open = false;
                            this.default_model_query
                                .update(cx, |input, cx| input.set_value("", window, cx));
                            cx.notify();
                        })));
                    index += 1;
                }
            }
            if groups.is_empty() {
                options = options.child(
                    txt(
                        lang.tr("settings.defaultModelNoMatch"),
                        12.0,
                        theme::faint(),
                    )
                    .px(px(8.0))
                    .py(px(8.0)),
                );
            }
            let search = div()
                .debug_selector(|| "default-model-search".to_string())
                .flex()
                .items_center()
                .gap(px(8.0))
                .h(px(34.0))
                .px(px(10.0))
                .rounded(px(8.0))
                .bg(rgb(theme::page()))
                .border_1()
                .border_color(rgb(theme::border()))
                .child(icon(IconName::Search, 12.0, theme::faint()))
                .child(
                    Input::new(&self.default_model_query)
                        .appearance(false)
                        .w_full()
                        .h(px(32.0)),
                );
            row = row.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(8.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(theme::border_soft()))
                    .bg(rgb(theme::page()))
                    .child(search)
                    .child(options),
            );
        }

        hairline_bottom(row)
            .border_color(rgb(theme::border_soft()))
            .into_any_element()
    }

    /// One provider card: the reference's row head, modernised to the pane's
    /// white-surface language, and the editor under it while this provider is
    /// the one being edited.
    fn provider_card(
        &self,
        id: &str,
        provider: &crate::settings::global::Provider,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let open = self.state.editing_provider.as_deref() == Some(id);
        let name = provider_label(id, provider.name.as_deref());
        let mut identity = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .child(
                txt(name.clone(), 16.0, theme::text())
                    .font_weight(FontWeight::SEMIBOLD)
                    .min_w_0()
                    .text_ellipsis()
                    .whitespace_nowrap(),
            );
        if provider.declared {
            identity = identity.child(
                hairline_all(
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .border_color(rgb(theme::border()))
                        .child(txt(lang.tr("settings.customTag"), 11.0, theme::muted())),
                )
                .into_any_element(),
            );
        }
        let in_vault = self.state.vault.contains(&crate::vault::provider_key(id))
            || provider.api_key_vault.is_some();
        if in_vault {
            identity = identity.child(
                div()
                    .debug_selector(|| format!("provider-key-{index}"))
                    .w(px(8.0))
                    .h(px(8.0))
                    .rounded_full()
                    .bg(rgb(theme::success()))
                    .into_any_element(),
            );
        }
        let owned = id.to_string();
        let head = identity.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .ml_auto()
                .child(
                    self.models_link(
                        format!("provider-edit-{index}"),
                        lang.tr("settings.editProvider"),
                    )
                    .on_click(cx.listener({
                        let owned = owned.clone();
                        move |this, _event, window, cx| {
                            load_provider_into_form(this, &owned, window, cx);
                            cx.notify();
                        }
                    })),
                )
                .child(
                    self.models_link(
                        format!("provider-remove-{index}"),
                        lang.tr("settings.modelsRemove"),
                    )
                    .on_click(cx.listener({
                        let owned = owned.clone();
                        move |this, _event, _window, cx| {
                            this.state.begin_provider_remove(&owned);
                            cx.notify();
                        }
                    })),
                ),
        );
        let mut card = hairline_all(
            div()
                .id(SharedString::from(format!("provider-{index}")))
                .debug_selector(move || format!("provider-{index}"))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(16.0))
                .mb(px(8.0))
                .rounded(px(14.0))
                .bg(rgb(theme::page()))
                .border_color(rgb(theme::border_soft()))
                .child(head),
        );
        if open {
            card = card.child(self.provider_editor(id, cx));
        }
        card.into_any_element()
    }

    /// One contributed provider, in the read-only shape the Models pane gives a
    /// package's endpoint.
    fn plugin_provider_card(
        &self,
        id: &str,
        provider: &crate::settings::global::Provider,
    ) -> AnyElement {
        let lang = self.state.lang;
        let name = provider_label(id, provider.name.as_deref());
        let owner = self
            .state
            .draft()
            .global
            .plugin_provider_owner(id)
            .unwrap_or_default()
            .to_string();
        let mut identity = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .child(
                txt(name, 16.0, theme::text())
                    .font_weight(FontWeight::SEMIBOLD)
                    .min_w_0()
                    .text_ellipsis()
                    .whitespace_nowrap(),
            )
            .child(
                hairline_all(
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .border_color(rgb(theme::border()))
                        .child(txt(
                            lang.tr("settings.pluginProviderTag"),
                            11.0,
                            theme::muted(),
                        )),
                )
                .into_any_element(),
            );
        if self.state.draft().global.provider_requires_key(id) {
            let in_vault = self.state.vault.contains(&crate::vault::provider_key(id));
            if in_vault {
                identity = identity.child(
                    div()
                        .w(px(8.0))
                        .h(px(8.0))
                        .rounded_full()
                        .bg(rgb(theme::success()))
                        .into_any_element(),
                );
            }
        }
        let head = identity.child(div().ml_auto().flex_none().child(txt(
            lang.tr("settings.pluginProviderHosted"),
            11.0,
            theme::faint(),
        )));
        let mut body = div().flex().flex_col().gap(px(6.0));
        body = body.child(txt(
            crate::i18n::tr_with(lang, "settings.pluginProviderHint", &owner),
            12.0,
            theme::faint(),
        ));
        let mut models: Vec<String> = provider
            .models
            .values()
            .map(|leaf| {
                leaf.name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| leaf.model.clone())
            })
            .collect();
        models.sort();
        for model in models {
            body = body.child(txt(model, 12.0, theme::muted()));
        }
        hairline_all(
            div()
                .id(SharedString::from(format!("plugin-provider-{id}")))
                .debug_selector({
                    let id = id.to_string();
                    move || format!("plugin-provider-{id}")
                })
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(16.0))
                .mb(px(8.0))
                .rounded(px(14.0))
                .bg(rgb(theme::page()))
                .border_color(rgb(theme::border_soft()))
                .child(head)
                .child(body),
        )
        .into_any_element()
    }

    /// The provider editor: the measured card head and the model list under
    /// it. One text engine per model row, so a refusal repaints its own row.
    fn provider_editor(&self, id: &str, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let mut body: Vec<AnyElement> = Vec::with_capacity(10);
        // The measured editor field order: the credential, then the fold that
        // holds the endpoint, the protocol and the display name.
        body.push(self.provider_api_key_field(id, cx));
        let open = self.models_advanced_open;
        body.push(
            self.plugin_list_row(PluginListRow {
                selector: "models-customized".to_string(),
                icon: self.plugin_icon(Some(IconName::Settings), None, theme::accent()),
                title: lang.tr("settings.customized"),
                title_pill: None,
                description: lang.tr("settings.customizedHint"),
                meta: String::new(),
                meta_ink: theme::faint(),
                trailing: if open {
                    icon(IconName::ChevronDown, 12.0, theme::faint()).into_any_element()
                } else {
                    icon(IconName::ChevronRight, 12.0, theme::faint()).into_any_element()
                },
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.models_advanced_open = !open;
                cx.notify();
            }))
            .into_any_element(),
        );
        if open {
            body.push(self.models_field(
                "settings.customBaseUrl",
                self.editor_input(&self.add_base_url, "field-editor-base-url".to_string()),
            ));
            body.push(self.models_field(
                "settings.displayName",
                self.editor_input(&self.add_display, "field-editor-display".to_string()),
            ));
            body.push(self.models_field("settings.apiMode", self.api_mode_choices(cx)));
            body.push(
                txt(lang.tr("settings.apiModeHint"), 12.0, theme::faint()).into_any_element(),
            );
            body.push(
                txt(lang.tr("settings.advancedHint"), 12.0, theme::faint()).into_any_element(),
            );
        }
        body.extend(self.model_list_rows(id, cx));
        if let Some(key) = self.state.provider_refusal {
            body.push(
                div()
                    .debug_selector(|| "provider-refusal".to_string())
                    .child(txt(lang.tr(key), 12.0, theme::error()))
                    .into_any_element(),
            );
        }
        let owned = id.to_string();
        let apply = div()
            .id(SharedString::from("models-apply"))
            .debug_selector(|| "models-apply".to_string())
            .flex()
            .items_center()
            .justify_center()
            .h(px(34.0))
            .px(px(16.0))
            .rounded(px(10.0))
            .bg(rgb(theme::accent()))
            .cursor_pointer()
            .hover(|style| style.opacity(0.9))
            .child(txt(lang.tr("settings.apply"), 12.0, theme::page()))
            .on_click(cx.listener({
                let owned = owned.clone();
                move |this, _event, window, cx| {
                    this.apply_provider_edit(&owned, window, cx);
                }
            }))
            .into_any_element();
        let cancel = hairline_all(
            div()
                .id(SharedString::from("models-editor-cancel"))
                .debug_selector(|| "models-editor-cancel".to_string())
                .flex()
                .items_center()
                .justify_center()
                .h(px(34.0))
                .px(px(16.0))
                .rounded(px(10.0))
                .bg(rgb(theme::page()))
                .border_color(rgb(theme::border()))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme::hover())))
                .child(txt(lang.tr("settings.cancel"), 12.0, theme::text()))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.state.editing_provider = None;
                    this.model_rows.clear();
                    this.models_advanced_open = false;
                    cx.notify();
                })),
        )
        .into_any_element();
        let actions = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .child(apply)
            .child(cancel);
        div()
            .id(SharedString::from("provider-editor"))
            .debug_selector(|| "provider-editor".to_string())
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(div().flex().flex_col().gap(px(8.0)).children(body))
            .child(actions)
            .into_any_element()
    }
    /// The API key row, including the vault chooser that names the source.
    fn provider_api_key_field(&self, id: &str, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let selected = self
            .state
            .draft()
            .global
            .providers
            .get(id)
            .and_then(|provider| provider.api_key_vault.as_deref())
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(str::to_string);
        let unlocked = self.state.vault.is_app_available();
        let mut column = div().flex().flex_col().gap(px(6.0));
        if unlocked {
            column = column.child(self.provider_vault_chooser(id, selected.as_deref(), cx));
        } else {
            if selected.is_some() {
                column = column.child(
                    div()
                        .debug_selector(|| "provider-vault-source-locked".to_string())
                        .child(txt(
                            vault_source_label(lang, selected.as_deref()),
                            12.0,
                            theme::faint(),
                        )),
                );
            }
            let hint = if self.state.vault.exists() {
                "settings.vaultUnlockToChoose"
            } else {
                "settings.vaultCreateToChoose"
            };
            column = column.child(
                div()
                    .debug_selector(|| "provider-vault-hint".to_string())
                    .child(txt(lang.tr(hint), 12.0, theme::faint())),
            );
        }
        if unlocked && selected.is_some() {
            column = column.child(
                div()
                    .debug_selector(|| "provider-vault-note".to_string())
                    .child(txt(
                        lang.tr("settings.vaultKeyFromVault"),
                        12.0,
                        theme::faint(),
                    )),
            );
        }
        self.models_field("settings.apiKey", column.into_any_element())
    }

    /// The vault source control: one button naming the current source, opening
    /// the unlocked vault's entry ids and a Clear row.
    fn provider_vault_chooser(
        &self,
        id: &str,
        selected: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let source = selected.map(str::to_string);
        let entries: Vec<String> = self
            .state
            .vault
            .entries()
            .map(|entries| entries.into_iter().map(|entry| entry.name).collect())
            .unwrap_or_default();
        let shell = cx.entity();
        let provider = id.to_string();
        let label = vault_source_label(lang, selected);
        let debug = if selected.is_some() {
            "provider-vault-source"
        } else {
            "provider-vault-choose"
        };
        let printed = label.clone();
        let shown = label.clone();
        div()
            .w_full()
            .debug_selector(move || debug.to_string())
            .child(
                Button::new("provider-api-key-vault")
                    .ghost()
                    .w_full()
                    .h(px(34.0))
                    .px(px(12.0))
                    .rounded(px(10.0))
                    .bg(rgb(theme::new_session_fill()))
                    .cursor_pointer()
                    .accessibility_label(label)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .debug_selector(move || {
                                        format!("provider-vault-label-{printed}")
                                    })
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(txt(shown, 14.0, theme::text())),
                            )
                            .child(icon(IconName::ChevronDown, 12.0, theme::faint())),
                    )
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let mut menu = menu.min_w(px(260.0));
                        if entries.is_empty() && source.is_none() {
                            return menu.item(
                                PopupMenuItem::new(lang.tr("settings.vaultNoEntries"))
                                    .disabled(true),
                            );
                        }
                        for entry in entries.iter() {
                            let picked = entry.clone();
                            let provider = provider.clone();
                            let pick = shell.clone();
                            let active = source.as_deref() == Some(entry.as_str());
                            menu = menu.item(
                                PopupMenuItem::new(entry.clone()).checked(active).on_click(
                                    move |_, window, cx| {
                                        pick.update(cx, |this, cx| {
                                            this.choose_provider_vault_key(
                                                &provider,
                                                Some(&picked),
                                                window,
                                                cx,
                                            );
                                        });
                                    },
                                ),
                            );
                        }
                        if source.is_some() {
                            let provider = provider.clone();
                            let pick = shell.clone();
                            menu = menu.item(PopupMenuItem::separator()).item(
                                PopupMenuItem::new(lang.tr("settings.vaultClear")).on_click(
                                    move |_, window, cx| {
                                        pick.update(cx, |this, cx| {
                                            this.choose_provider_vault_key(
                                                &provider, None, window, cx,
                                            );
                                        });
                                    },
                                ),
                            );
                        }
                        menu
                    }),
            )
            .into_any_element()
    }
    /// The add card's API key row, with the same vault chooser as the editor.
    fn add_api_key_field(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let selected = self
            .add_key_vault
            .as_deref()
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(str::to_string);
        let unlocked = self.state.vault.is_app_available();
        // Same rule as the editor: app access keeps the chooser available even
        // while the admin view is locked.
        let mut column = div().flex().flex_col().gap(px(6.0));
        if unlocked {
            column = column.child(self.add_vault_chooser(selected.as_deref(), cx));
        } else {
            if selected.is_some() {
                column = column.child(
                    div()
                        .debug_selector(|| "add-vault-source-locked".to_string())
                        .child(txt(
                            vault_source_label(lang, selected.as_deref()),
                            12.0,
                            theme::faint(),
                        )),
                );
            }
            let hint = if self.state.vault.exists() {
                "settings.vaultUnlockToChoose"
            } else {
                "settings.vaultCreateToChoose"
            };
            column = column.child(
                div()
                    .debug_selector(|| "add-vault-hint".to_string())
                    .child(txt(lang.tr(hint), 12.0, theme::faint())),
            );
        }
        if unlocked && selected.is_some() {
            column = column.child(div().debug_selector(|| "add-vault-note".to_string()).child(
                txt(lang.tr("settings.vaultKeyFromVault"), 12.0, theme::faint()),
            ));
        }
        self.models_field("settings.apiKey", column.into_any_element())
    }

    /// The add card's vault source control, matching the editor's chooser.
    fn add_vault_chooser(&self, selected: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let source = selected.map(str::to_string);
        let entries: Vec<String> = self
            .state
            .vault
            .entries()
            .map(|entries| entries.into_iter().map(|entry| entry.name).collect())
            .unwrap_or_default();
        let shell = cx.entity();
        let label = vault_source_label(lang, selected);
        let debug = if selected.is_some() {
            "add-vault-source"
        } else {
            "add-vault-choose"
        };
        let printed = label.clone();
        let shown = label.clone();
        div()
            .w_full()
            .debug_selector(move || debug.to_string())
            .child(
                Button::new("add-api-key-vault")
                    .ghost()
                    .w_full()
                    .h(px(34.0))
                    .px(px(12.0))
                    .rounded(px(10.0))
                    .bg(rgb(theme::new_session_fill()))
                    .cursor_pointer()
                    .accessibility_label(label)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .debug_selector(move || format!("add-vault-label-{printed}"))
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(txt(shown, 14.0, theme::text())),
                            )
                            .child(icon(IconName::ChevronDown, 12.0, theme::faint())),
                    )
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let mut menu = menu.min_w(px(260.0));
                        if entries.is_empty() && source.is_none() {
                            return menu.item(
                                PopupMenuItem::new(lang.tr("settings.vaultNoEntries"))
                                    .disabled(true),
                            );
                        }
                        for entry in entries.iter() {
                            let picked = entry.clone();
                            let pick = shell.clone();
                            let active = source.as_deref() == Some(entry.as_str());
                            menu = menu.item(
                                PopupMenuItem::new(entry.clone()).checked(active).on_click(
                                    move |_, window, cx| {
                                        pick.update(cx, |this, cx| {
                                            this.choose_add_vault_key(Some(&picked), window, cx);
                                        });
                                    },
                                ),
                            );
                        }
                        if source.is_some() {
                            let pick = shell.clone();
                            menu = menu.item(PopupMenuItem::separator()).item(
                                PopupMenuItem::new(lang.tr("settings.vaultClear")).on_click(
                                    move |_, window, cx| {
                                        pick.update(cx, |this, cx| {
                                            this.choose_add_vault_key(None, window, cx);
                                        });
                                    },
                                ),
                            );
                        }
                        menu
                    }),
            )
            .into_any_element()
    }
    /// Watch the open model rows' engines: the resolved context length the
    /// row reports is derived from what is typed, so a keystroke repaints it.
    pub(crate) fn watch_model_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model_row_subs.clear();
        let inputs: Vec<Entity<InputState>> = self
            .model_rows
            .iter()
            .flat_map(|row| [row.id.clone(), row.context_window.clone()])
            .collect();
        for input in inputs {
            self.model_row_subs.push(cx.subscribe_in(
                &input,
                window,
                |_this: &mut Self,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Self>| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                },
            ));
        }
    }
    /// Commit the editor: the connection it holds, then every model leaf.
    pub(crate) fn apply_provider_edit(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let base_url = self.add_base_url.read(cx).value().trim().to_string();
        let name = self.add_display.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.state.provider_refusal =
                Some(crate::settings::provider::ProviderRefusal::NameEmpty.key());
            cx.notify();
            return;
        }
        if base_url.is_empty() {
            self.state.provider_refusal =
                Some(crate::settings::provider::ProviderRefusal::NeedsBaseUrl.key());
            cx.notify();
            return;
        }
        if let Some(refusal) = crate::settings::provider::base_url_refusal(&base_url) {
            self.state.provider_refusal = Some(refusal.key());
            cx.notify();
            return;
        }
        let mut rows: Vec<(String, crate::settings::global::ModelEntry)> =
            Vec::with_capacity(self.model_rows.len());
        for row in &self.model_rows {
            let display = row.name.read(cx).value().trim().to_string();
            let mut leaf = row.entry.clone();
            leaf.model = row.id.read(cx).value().trim().to_string();
            leaf.name = (!display.is_empty()).then_some(display);
            let context = row.context_window.read(cx).value().trim().to_string();
            if context.is_empty() {
                leaf.context_window = None;
            } else {
                match parse_capacity(&context) {
                    Some(value) if value > 0 && value <= u32::MAX as usize => {
                        leaf.context_window = Some(value as u32);
                    }
                    _ => {
                        self.state.provider_refusal = Some("settings.models.modelContextInvalid");
                        cx.notify();
                        return;
                    }
                }
            }
            let threshold = row
                .auto_compact_threshold
                .read(cx)
                .value()
                .trim()
                .to_string();
            if threshold.is_empty() {
                leaf.auto_compact_threshold = None;
            } else {
                match parse_capacity(&threshold) {
                    Some(value) if value > 0 && value <= u32::MAX as usize => {
                        leaf.auto_compact_threshold = Some(value as u32);
                    }
                    _ => {
                        self.state.provider_refusal = Some("settings.models.modelThresholdInvalid");
                        cx.notify();
                        return;
                    }
                }
            }
            rows.push((row.key.clone(), leaf));
        }
        self.state.provider_refusal = None;
        for (key, leaf) in rows {
            if let Err(refusal) = self.state.update_model(id, &key, &leaf) {
                self.state.provider_refusal = Some(refusal.key());
            }
        }
        let owned = id.to_string();
        self.state.set_provider_connection(&owned, &base_url);
        self.state.set_provider_name(&owned, &name);
        self.state.editing_provider = None;
        self.model_rows.clear();
        self.models_advanced_open = false;
        self.reload_model_rows(&owned, window, cx);
    }
    /// The model list: the measured head, one entry per leaf and the add row.
    fn model_list_rows(&self, id: &str, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let lang = self.state.lang;
        let mut rows: Vec<AnyElement> = Vec::with_capacity(self.model_rows.len() + 3);
        let customized = !self.model_rows.is_empty();
        // The head carries the inherited/customized meta and the reset link,
        // which drops the whole catalog override in one press.
        let owned = id.to_string();
        let reset = self
            .models_link("models-reset".to_string(), lang.tr("settings.resetModels"))
            .on_click(cx.listener({
                let owned = owned.clone();
                move |this, _event, _window, cx| {
                    this.state.remove_provider(&owned);
                    this.model_rows.clear();
                    this.state.editing_provider = None;
                    this.models_advanced_open = false;
                    // A provider that is gone cannot be asked, so the
                    // trigger stops naming an ask that will never land.
                    this.models_fetching = false;
                    cx.notify();
                }
            }));
        // While the ask is in flight the trigger names the ask, so a
        // second press does not start a second request.
        let fetch_label = if self.models_fetching {
            lang.tr("settings.fetching")
        } else {
            lang.tr("settings.models.fetchModels")
        };
        let fetch = self
            .models_link("models-fetch".to_string(), fetch_label)
            .on_click(cx.listener({
                let owned = owned.clone();
                move |this, _event, _window, cx| {
                    this.fetch_models(&owned, cx);
                }
            }));
        let heading = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        txt(lang.tr("settings.models"), 14.0, theme::text())
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(2.0))
                            .child(reset)
                            .child(fetch),
                    ),
            )
            .child(txt(
                if customized {
                    lang.tr("settings.modelsCustomized")
                } else {
                    lang.tr("settings.modelsInherited")
                },
                12.0,
                theme::faint(),
            ));
        rows.push(heading.into_any_element());
        if !customized {
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .py(px(12.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(rgb(theme::border_soft()))
                    .child(txt(lang.tr("settings.modelsEmpty"), 12.0, theme::faint()))
                    .into_any_element(),
            );
        }
        for index in 0..self.model_rows.len() {
            rows.push(self.model_row(id, index, cx));
        }
        rows.extend(self.fetch_rows(id, cx));
        let new_id_selector = SharedString::from("model-new-id");
        let new_name_selector = SharedString::from("model-new-name");
        let typed_id = self.new_model_id.read(cx).value().trim().to_string();
        let add = div()
            .id(SharedString::from("model-add"))
            .debug_selector(|| "model-add".to_string())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .h(px(34.0))
            .px(px(14.0))
            .rounded(px(999.0))
            .bg(rgb(theme::new_session_fill()))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(icon(IconName::Plus, 12.0, theme::text()))
            .child(txt(lang.tr("settings.addModel"), 12.0, theme::text()))
            .on_click(cx.listener({
                let owned = owned.clone();
                move |this, _event, window, cx| {
                    let typed = this.new_model_id.read(cx).value().trim().to_string();
                    let named = this.new_model_name.read(cx).value().trim().to_string();
                    let outcome = this.state.add_model(&owned, &typed, &named, &typed, "");
                    this.state.provider_refusal = outcome.err().map(|refusal| refusal.key());
                    if outcome.is_ok() {
                        this.new_model_id.update(cx, |state, cx| {
                            state.set_value(String::new(), window, cx);
                        });
                        this.new_model_name.update(cx, |state, cx| {
                            state.set_value(String::new(), window, cx);
                        });
                    }
                    this.reload_model_rows(&owned, window, cx);
                }
            }));
        rows.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(hairline_all(
                            Input::new(&self.new_model_id)
                                .id(SharedString::from("model-new-id-field"))
                                .appearance(false)
                                .w_full()
                                .h(px(34.0))
                                .rounded(px(10.0))
                                .bg(rgb(theme::page()))
                                .border_color(rgb(theme::border_soft()))
                                .px(px(10.0)),
                        ))
                        .debug_selector(move || new_id_selector.to_string()),
                )
                .when(!typed_id.is_empty(), |row| {
                    row.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(hairline_all(
                                Input::new(&self.new_model_name)
                                    .id(SharedString::from("model-new-name-field"))
                                    .appearance(false)
                                    .w_full()
                                    .h(px(34.0))
                                    .rounded(px(10.0))
                                    .bg(rgb(theme::page()))
                                    .border_color(rgb(theme::border_soft()))
                                    .px(px(10.0)),
                            ))
                            .debug_selector(move || new_name_selector.to_string()),
                    )
                })
                .child(add)
                .into_any_element(),
        );
        rows
    }

    /// Rebuild the per-row engines from the tree, so the pane never holds a
    /// second copy of a leaf it is only echoing.
    pub(crate) fn reload_model_rows(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let provider = self.state.draft().global.providers.get(id).cloned();
        let Some(provider) = provider else {
            self.model_rows.clear();
            cx.notify();
            return;
        };
        let lang = self.state.lang;
        let id_hint = crate::i18n::tr(lang, "settings.modelId");
        let name_hint = crate::i18n::tr(lang, "settings.providerDisplayName");
        let context_hint = crate::i18n::tr(lang, "settings.models.contextWindowPlaceholder");
        let threshold_hint =
            crate::i18n::tr(lang, "settings.models.autoCompactThresholdPlaceholder");
        self.model_rows = provider
            .models
            .iter()
            .map(|(key, entry)| ModelRowEditor {
                key: key.clone(),
                entry: entry.clone(),
                id: cx.new(|cx| InputState::new(window, cx).placeholder(id_hint.clone())),
                name: cx.new(|cx| InputState::new(window, cx).placeholder(name_hint.clone())),
                context_window: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(context_hint.clone())
                        .validate(digits_only)
                }),
                auto_compact_threshold: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(threshold_hint.clone())
                        .validate(digits_only)
                }),
                open: false,
            })
            .collect();
        for (row, (_, entry)) in self.model_rows.iter_mut().zip(provider.models.iter()) {
            set_value(&row.id, entry.model.clone(), window, cx);
            set_value(
                &row.name,
                entry.name.clone().unwrap_or_default(),
                window,
                cx,
            );
            set_value(
                &row.context_window,
                entry
                    .context_window
                    .map(|value| value.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            );
            set_value(
                &row.auto_compact_threshold,
                entry
                    .auto_compact_threshold
                    .map(|value| value.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            );
        }
        self.watch_model_rows(window, cx);
        cx.notify();
    }

    /// The endpoint model picker: what a successful fetch returned, which of
    /// it is ticked, and the adopt control that turns the ticks into rows.
    fn fetch_rows(&self, id: &str, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut rows: Vec<AnyElement> = Vec::new();
        if self.models_fetch_needs_base_url {
            rows.push(
                txt(
                    self.state.lang.tr("settings.models.fetchNeedsBaseUrl"),
                    12.0,
                    theme::error(),
                )
                .into_any_element(),
            );
            return rows;
        }
        if self.models_fetch_failed {
            rows.push(
                txt(
                    self.state.lang.tr("settings.models.fetchEmpty"),
                    12.0,
                    theme::faint(),
                )
                .into_any_element(),
            );
            return rows;
        }
        let Some(fetched) = self.models_fetched.clone() else {
            return rows;
        };
        let lang = self.state.lang;
        let query = self.state.picker_query.trim().to_ascii_lowercase();
        let shown: Vec<String> = fetched
            .iter()
            .filter(|model| query.is_empty() || model.to_ascii_lowercase().contains(&query))
            .cloned()
            .collect();
        let empty = shown.is_empty();
        rows.push(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .rounded(px(12.0))
                .bg(rgb(theme::page()))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .child(txt(
                    lang.tr("settings.models.fetchTitle"),
                    12.0,
                    theme::text(),
                ))
                .children(shown.iter().enumerate().map(|(index, model)| {
                    let ticked = self.models_selected.contains(model);
                    let pick = model.clone();
                    div()
                        .id(SharedString::from(format!("fetch-{index}")))
                        .debug_selector(|| format!("fetch-{index}"))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .h(px(28.0))
                        .px(px(8.0))
                        .rounded(px(8.0))
                        .cursor_pointer()
                        .child(icon(
                            if ticked {
                                IconName::Check
                            } else {
                                IconName::Plus
                            },
                            12.0,
                            theme::text(),
                        ))
                        .child(txt(model.clone(), 12.0, theme::text()).flex_1())
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.toggle_fetched_model(&pick);
                            cx.notify();
                        }))
                        .into_any_element()
                }))
                .when(empty, |box_| {
                    box_.child(
                        div()
                            .id(SharedString::from("fetch-empty"))
                            .debug_selector(|| "fetch-empty".to_string())
                            .child(
                                txt(lang.tr("settings.models.fetchEmpty"), 12.0, theme::faint())
                                    .into_any_element(),
                            )
                            .into_any_element(),
                    )
                })
                .child({
                    let owned = id.to_string();
                    div()
                        .id(SharedString::from("fetch-adopt"))
                        .debug_selector(|| "fetch-adopt".to_string())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .h(px(28.0))
                        .px(px(10.0))
                        .rounded(px(8.0))
                        .bg(rgb(theme::accent()))
                        .cursor_pointer()
                        .child(txt(lang.tr("settings.addSelected"), 12.0, theme::page()))
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.add_selected_models(&owned, window, cx);
                        }))
                        .into_any_element()
                })
                .into_any_element(),
        );
        rows
    }

    /// One model row in the Extensions pane's row language: a 56px line
    /// holding the two 34px fields, the chevron and the quiet trash, with the
    /// declared input types under it while it is open.
    fn model_row(&self, id: &str, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let Some(row) = self.model_rows.get(index) else {
            return div().into_any_element();
        };
        let id_input = hairline_all(
            Input::new(&row.id)
                .appearance(false)
                .flex_1()
                .h(px(34.0))
                .rounded(px(10.0))
                .bg(rgb(theme::page()))
                .border_color(rgb(theme::border_soft()))
                .px(px(10.0)),
        );
        let name_input = hairline_all(
            Input::new(&row.name)
                .appearance(false)
                .flex_1()
                .h(px(34.0))
                .rounded(px(10.0))
                .bg(rgb(theme::page()))
                .border_color(rgb(theme::border_soft()))
                .px(px(10.0)),
        );
        let open = row.open;
        let tip = lang.tr("settings.models.modelAdvanced");
        let chevron = div()
            .id(SharedString::from(format!("model-row-{index}")))
            .debug_selector(move || format!("model-row-{index}"))
            .flex()
            .items_center()
            .justify_center()
            .w(px(28.0))
            .h(px(28.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(if open {
                icon(IconName::ChevronDown, 12.0, theme::faint())
            } else {
                icon(IconName::ChevronRight, 12.0, theme::faint())
            })
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                if let Some(row) = this.model_rows.get_mut(index) {
                    row.open = !open;
                }
                cx.notify();
            }))
            .into_any_element();
        let context_input = row.context_window.clone();
        let threshold_input = row.auto_compact_threshold.clone();
        let owned = id.to_string();
        let key = row.key.clone();
        let leaf = key.clone();
        let trash = div()
            .id(SharedString::from(format!("model-row-remove-{index}")))
            .debug_selector(move || format!("model-row-remove-{index}"))
            .flex()
            .items_center()
            .justify_center()
            .w(px(28.0))
            .h(px(28.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(icon(IconName::Trash, 14.0, theme::faint()))
            .on_click(cx.listener({
                let owned = owned.clone();
                move |this, _event, window, cx| {
                    this.state.remove_model(&owned, &key);
                    this.reload_model_rows(&owned, window, cx);
                }
            }))
            .into_any_element();
        let entry = div()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(56.0))
                    .px(px(8.0))
                    .rounded(px(8.0))
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .child(id_input)
                    .child(name_input)
                    .child(chevron)
                    .child(trash),
            )
            .when(open, |row| {
                row.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .px(px(8.0))
                        .pb(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .child(self.model_input_types(id, &leaf, index, cx))
                                .child(self.model_context_readout(index, cx)),
                        )
                        .child(self.model_capacity_field(
                            &context_input,
                            "settings.models.contextWindow",
                            "model-row-context",
                            index,
                        ))
                        .child(self.model_capacity_field(
                            &threshold_input,
                            "settings.models.autoCompactThreshold",
                            "model-row-threshold",
                            index,
                        )),
                )
            });
        entry.into_any_element()
    }

    /// The context length one model row resolves to, on the line its input
    /// types share: the typed window, else what the id's family implies, else
    /// the fact that nothing knows. It reads the engines, not the saved leaf,
    /// so the number follows the row as it is edited.
    fn model_context_readout(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let Some(row) = self.model_rows.get(index) else {
            return div().into_any_element();
        };
        let typed = row.context_window.read(cx).value().trim().to_string();
        let declared = parse_capacity(&typed).filter(|window| *window > 0);
        let model = row.id.read(cx).value().trim().to_string();
        let detected = crate::settings::context_window::detect(&model);
        let readout = div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(txt(
                lang.tr("settings.models.contextLength"),
                12.0,
                theme::faint(),
            ))
            .child(match (declared, detected) {
                (Some(window), _) => {
                    let value = crate::runtime::format::exact_tokens(window as u64);
                    txt(value.clone(), 12.0, theme::muted())
                        .debug_selector(move || format!("model-row-context-set-{index}-{value}"))
                        .into_any_element()
                }
                (None, Some(window)) => {
                    let value = crate::runtime::format::exact_tokens(window as u64);
                    txt(
                        format!(
                            "{value} · {}",
                            lang.tr("settings.models.contextLengthDetected")
                        ),
                        12.0,
                        theme::muted(),
                    )
                    .debug_selector(move || format!("model-row-context-detected-{index}-{window}"))
                    .into_any_element()
                }
                (None, None) => txt(
                    lang.tr("settings.models.contextLengthUnknown"),
                    12.0,
                    theme::muted(),
                )
                .debug_selector(move || format!("model-row-context-unknown-{index}"))
                .into_any_element(),
            });
        readout.into_any_element()
    }

    /// One numeric model option inside the advanced part of a model row.
    fn model_capacity_field(
        &self,
        input: &Entity<InputState>,
        label: &'static str,
        selector: &'static str,
        index: usize,
    ) -> AnyElement {
        let lang = self.state.lang;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .w(px(150.0))
                    .flex_none()
                    .child(txt(lang.tr(label), 12.0, theme::faint())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(hairline_all(
                        Input::new(input)
                            .id(SharedString::from(format!("{selector}-{index}")))
                            .appearance(false)
                            .w_full()
                            .h(px(34.0))
                            .rounded(px(10.0))
                            .bg(rgb(theme::page()))
                            .border_color(rgb(theme::border_soft()))
                            .px(px(10.0)),
                    ))
                    .debug_selector(move || format!("{selector}-{index}")),
            )
            .into_any_element()
    }

    /// The declared input types of one model, as the reference's
    /// `ModelInputTypes` checkbox pair: the last one standing cannot be turned
    /// off, so a model never ends up with nothing to send.
    fn model_input_types(
        &self,
        id: &str,
        key: &str,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let draft = self.state.draft();
        let declared = draft.global.input_types_of(id, key);
        let owned = id.to_string();
        let mut row = div().flex().flex_row().items_center().gap(px(16.0));
        for entry in ["text", "image"] {
            let id = owned.clone();
            let key = key.to_string();
            let kind = entry.to_string();
            let checked = declared.iter().any(|entry| entry.as_str() == kind);
            let locked =
                declared.len() == 1 && declared.first().map(String::as_str) == Some(kind.as_str());
            let image = kind == "image";
            let tag = kind.clone();
            row = row.child(
                div()
                    .id(SharedString::from(format!("model-input-{index}-{kind}")))
                    .debug_selector(move || format!("model-input-{index}-{tag}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .opacity(if locked { 0.4 } else { 1.0 })
                    .child(if checked {
                        icon(IconName::Check, 12.0, theme::text())
                    } else {
                        icon(IconName::Plus, 12.0, theme::faint())
                    })
                    .child(txt(
                        if image {
                            lang.tr("settings.inputImage")
                        } else {
                            lang.tr("settings.inputText")
                        },
                        12.0,
                        theme::muted(),
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.state.toggle_model_input(&id, &key, &kind);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        row.into_any_element()
    }

    /// The measured editor field: a label, and the control under it.
    fn editor_field(&self, label: &'static str, control: AnyElement) -> AnyElement {
        let lang = self.state.lang;
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div().flex().items_center().gap(px(10.0)).child(
                    txt(lang.tr(label), 12.0, theme::muted()).font_weight(FontWeight::MEDIUM),
                ),
            )
            .child(control)
            .into_any_element()
    }

    /// The models pane's field: a 12px faint label above its control, 6px
    /// apart. The Extensions rows put their labels in the faint tone, and the
    /// pane follows that language rather than the older weighted label.
    fn models_field(&self, label: &'static str, control: AnyElement) -> AnyElement {
        let lang = self.state.lang;
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(txt(lang.tr(label), 12.0, theme::faint()))
            .child(control)
            .into_any_element()
    }

    /// A quiet 12px text action: no fill at rest, the Extensions pane's hover
    /// surface under the pointer. The caller supplies the click behaviour, so
    /// one definition keeps every card action the same size and ink.
    fn models_link(&self, id: String, label: String) -> Stateful<Div> {
        let debug = id.clone();
        div()
            .id(SharedString::from(id))
            .debug_selector(move || debug.clone())
            .flex()
            .items_center()
            .h(px(24.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(txt(label, 12.0, theme::muted()))
    }

    /// A bare text input: the measured input, without the kit's wrapper chrome.
    fn editor_input(&self, input: &Entity<InputState>, id: String) -> AnyElement {
        let selector = id.clone();
        let field = Input::new(input)
            .appearance(false)
            .w_full()
            .h(px(36.0))
            .rounded(px(8.0))
            .bg(rgb(theme::page()))
            .border_1()
            .border_color(rgb(theme::border()))
            .px(px(12.0))
            .into_any_element();
        div()
            .id(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .w_full()
            .child(field)
            .into_any_element()
    }

    /// The editor's multiline field, for text that is a list (one per line).
    fn editor_textarea(&self, input: &Entity<TextareaState>, id: String) -> AnyElement {
        let selector = id.clone();
        let field = div()
            .w_full()
            .h(px(72.0))
            .rounded(px(8.0))
            .bg(rgb(theme::page()))
            .border_1()
            .border_color(rgb(theme::border()))
            .p(px(8.0))
            .child(Textarea::new(input).appearance(false))
            .into_any_element();
        div()
            .id(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .w_full()
            .child(field)
            .into_any_element()
    }

    /// The editor's protocol segments: a pick writes the open provider's
    /// family protocol, leaving the typed address alone.
    fn api_mode_choices(&self, cx: &mut Context<Self>) -> AnyElement {
        let open = self.state.editing_provider.clone().unwrap_or_default();
        let current = self.state.draft().global.family_protocol_of(&open);
        self.protocol_choices(current, Some(open), cx)
    }

    /// The add card's protocol segments: a pending choice on the card itself,
    /// because the provider does not exist yet and the editor's leaf is not
    /// there to write. Create lands the choice on the new provider.
    fn add_api_mode_choices(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = self
            .add_api_mode
            .clone()
            .unwrap_or_else(|| crate::settings::provider::DEFAULT_PROTOCOL.to_string());
        self.protocol_choices(current, None, cx)
    }

    /// The measured protocol picker: three segments, the chosen one filled.
    /// Changing the protocol leaves the typed address alone, the way the
    /// reference does. `target` names the provider whose family protocol a
    /// pick writes; `None` is the add card, whose pick waits on the Shell
    /// until Create.
    fn protocol_choices(
        &self,
        current: String,
        target: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let mut row = div().flex().flex_row().gap(px(4.0));
        for protocol in crate::settings::provider::PROTOCOLS {
            let owned = target.clone();
            let mode = protocol.to_string();
            let tag = mode.clone();
            let chosen = current == tag;
            let label = match mode.as_str() {
                "responses" => lang.tr("settings.apiResponses"),
                "anthropic" => lang.tr("settings.apiAnthropic"),
                _ => lang.tr("settings.apiChat"),
            };
            row = row.child(
                div()
                    .id(SharedString::from(format!("api-mode-{mode}")))
                    .debug_selector(move || format!("api-mode-{tag}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(36.0))
                    .px(px(12.0))
                    .rounded(px(8.0))
                    .bg(if chosen {
                        rgb(theme::solid_fill())
                    } else {
                        rgb(theme::page())
                    })
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .cursor_pointer()
                    .child(txt(
                        label,
                        14.0,
                        if chosen {
                            theme::solid_ink()
                        } else {
                            theme::text()
                        },
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        match owned.clone() {
                            Some(id) => {
                                this.state
                                    .draft_mut()
                                    .global
                                    .set_family_protocol(&id, &mode);
                            }
                            None => this.add_api_mode = Some(mode.clone()),
                        }
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        row.into_any_element()
    }
    /// The full-width soft add control, and the card it swaps for once it is
    /// open.
    pub(crate) fn add_provider_block(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        if !self.models_add_open {
            return div()
                .w_full()
                .child(
                    div()
                        .id(SharedString::from("provider-add"))
                        .debug_selector(|| "provider-add".to_string())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .h(px(34.0))
                        .w_full()
                        .rounded(px(10.0))
                        .bg(rgb(theme::new_session_fill()))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme::hover())))
                        .child(icon(IconName::Plus, 12.0, theme::text()))
                        .child(txt(lang.tr("settings.add"), 12.0, theme::text()))
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            let addable = this.state.draft().global.addable_providers();
                            this.models_add_route = if addable.is_empty() {
                                ModelsAddRoute::Custom
                            } else {
                                ModelsAddRoute::Catalogue
                            };
                            this.models_add_open = true;
                            this.add_key_vault = None;
                            set_value(&this.add_display, String::new(), window, cx);
                            set_value(&this.add_route, String::new(), window, cx);
                            set_value(&this.add_base_url, String::new(), window, cx);
                            this.add_api_mode = None;
                            cx.notify();
                        }))
                        .into_any_element(),
                )
                .into_any_element();
        }
        self.add_card(cx)
    }

    /// The add card: the measured segmented control, then the panel the chosen
    /// route owns.
    fn add_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let route = self.models_add_route;
        let mut modes = div().flex().flex_row().gap(px(4.0));
        for (kind, label) in [
            (ModelsAddRoute::Catalogue, lang.tr("settings.addCatalog")),
            (ModelsAddRoute::Custom, lang.tr("settings.addCustom")),
        ] {
            let chosen = kind == route;
            modes = modes.child(
                div()
                    .id(SharedString::from(format!("add-route-{kind:?}")))
                    .debug_selector(move || format!("add-route-{kind:?}"))
                    .flex()
                    .items_center()
                    .h(px(32.0))
                    .px(px(12.0))
                    .rounded(px(8.0))
                    .bg(if chosen {
                        rgb(theme::solid_fill())
                    } else {
                        rgb(theme::page())
                    })
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .cursor_pointer()
                    .child(txt(
                        label,
                        12.0,
                        if chosen {
                            theme::solid_ink()
                        } else {
                            theme::text()
                        },
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.models_add_route = kind;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        // One line of purpose under the switch, the way the reference explains
        // what each route is for.
        let purpose = if route == ModelsAddRoute::Catalogue {
            lang.tr("settings.addCatalogHint")
        } else {
            lang.tr("settings.addCustomHint")
        };
        let panel = div().flex().flex_col().gap(px(14.0)).pt(px(12.0));
        let panel = match route {
            ModelsAddRoute::Catalogue => panel.child(self.catalogue_pick(cx)),
            ModelsAddRoute::Custom => panel.child(self.custom_panel(cx)),
        };
        let card = hairline_all(
            div()
                .id(SharedString::from("models-add-card"))
                .debug_selector(|| "models-add-card".to_string())
                .flex()
                .flex_col()
                .gap(px(12.0))
                .py(px(14.0))
                .px(px(16.0))
                .rounded(px(16.0))
                .bg(rgb(theme::page()))
                .border_color(rgb(theme::border_soft()))
                .child(modes)
                .child(txt(purpose, 12.0, theme::faint()))
                .child(panel),
        );
        card.into_any_element()
    }

    /// The catalogue route: the reference's `Provider` label and its `select`,
    /// then the key field and the create action.
    fn catalogue_pick(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let addable = self.state.draft().global.addable_providers();
        let chosen = self
            .catalogue_choice
            .clone()
            .or_else(|| addable.first().cloned());
        let Some(chosen) = chosen else {
            return txt(lang.tr("settings.modelsEmpty"), 12.0, theme::faint()).into_any_element();
        };
        // The closed box: the provider id on the left, the chevron at the
        // right, with the measured inner padding reserving the room for it.
        let closed = hairline_all(
            div()
                .id(SharedString::from("catalogue-select"))
                .debug_selector(|| "catalogue-select".to_string())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .max_w(px(240.0))
                .h(px(32.0))
                .px(px(10.0))
                .pr(px(32.0))
                .rounded(px(8.0))
                .bg(rgb(theme::page()))
                .border_color(rgb(theme::border()))
                .cursor_pointer()
                .child(txt(chosen.clone(), 14.0, theme::text()))
                .child(icon(IconName::ChevronDown, 12.0, theme::faint()))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.catalogue_open = !this.catalogue_open;
                    cx.notify();
                })),
        );
        let mut boxed = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(closed.into_any_element());
        if self.catalogue_open {
            // The open list: every provider id the file does not carry yet,
            // the chosen one marked, and a pick that also closes again.
            let mut options = hairline_all(
                div()
                    .flex()
                    .flex_col()
                    .py(px(4.0))
                    .rounded(px(8.0))
                    .bg(rgb(theme::page()))
                    .border_color(rgb(theme::border())),
            );
            for id in &addable {
                let owned = id.clone();
                let selected = *id == chosen;
                options = options.child(
                    div()
                        .id(SharedString::from(format!("catalogue-option-{id}")))
                        .debug_selector(move || format!("catalogue-option-{id}"))
                        .flex()
                        .flex_row()
                        .items_center()
                        .h(px(28.0))
                        .px(px(10.0))
                        .bg(if selected {
                            rgb(theme::hover())
                        } else {
                            rgb(theme::page())
                        })
                        .cursor_pointer()
                        .child(txt(id.clone(), 14.0, theme::text()))
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.catalogue_choice = Some(owned.clone());
                            this.catalogue_open = false;
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }
            boxed = boxed.child(options.into_any_element());
        }
        let named = self.add_display.read(cx).value().trim().to_string();
        let mut column = div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(self.editor_field("settings.provider", boxed.into_any_element()))
            .child(self.editor_field(
                "settings.displayName",
                self.editor_input(&self.add_display, "add-display".to_string()),
            ))
            .child(self.add_api_key_field(cx));
        if named.is_empty() {
            column = column.child(self.add_note(lang.tr("settings.providerNameEmpty")));
        }
        column
            .child(self.add_actions(&chosen, cx))
            .into_any_element()
    }

    /// The custom route: the measured field order, and the create button that
    /// refuses to fire until every required field is filled.
    fn custom_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let route = self.add_route.read(cx).value().trim().to_string();
        let named = self.add_display.read(cx).value().trim().to_string();
        let base_url = self.add_base_url.read(cx).value().trim().to_string();
        let taken = self.state.draft().global.providers.contains_key(&route);
        let address = crate::settings::provider::base_url_refusal(&base_url);
        let mut column = div().flex().flex_col().gap(px(14.0));
        column = column.child(self.editor_field(
            "settings.customRoute",
            self.editor_input(&self.add_route, "add-route".to_string()),
        ));
        if route.is_empty() {
            column = column.child(self.add_note(lang.tr("settings.providerIdRequired")));
        } else if taken {
            column = column.child(self.add_note(lang.tr("settings.providerIdTaken")));
            // A taken id is not a dead end: the provider behind it is editable,
            // so the card offers its editor and hands the typed connection over.
            let owned = route.clone();
            column = column.child(
                self.models_link(
                    "add-edit-taken".to_string(),
                    lang.tr("settings.providerIdTakenEdit"),
                )
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.edit_taken_provider(&owned, window, cx);
                })),
            );
        } else if let Some(refusal) = crate::settings::provider::id_refusal(&route) {
            column = column.child(self.add_note(lang.tr(refusal.key())));
        } else {
            column = column.child(
                txt(lang.tr("settings.customRouteHint"), 12.0, theme::faint()).into_any_element(),
            );
        }
        column = column
            .child(self.editor_field(
                "settings.displayName",
                self.editor_input(&self.add_display, "add-display".to_string()),
            ))
            .child(self.editor_field(
                "settings.customBaseUrl",
                self.editor_input(&self.add_base_url, "add-base-url".to_string()),
            ))
            .child(self.editor_field("settings.apiMode", self.add_api_mode_choices(cx)))
            .child(txt(lang.tr("settings.apiModeHint"), 12.0, theme::faint()).into_any_element())
            .child(self.add_api_key_field(cx));
        // The refusals the reference prints above the create button, in the
        // order it checks them.
        if named.is_empty() {
            column = column.child(self.add_note(lang.tr("settings.providerNameEmpty")));
        }
        if base_url.is_empty() {
            column = column.child(self.add_note(lang.tr("settings.models.customNeedsBaseUrl")));
        } else if let Some(refusal) = address {
            column = column.child(self.add_note(lang.tr(refusal.key())));
        }
        column
            .child(self.add_actions(&route, cx))
            .into_any_element()
    }

    /// One line of refusal copy, the measured inline error style.
    fn add_note(&self, copy: String) -> AnyElement {
        txt(copy, 12.0, theme::error()).into_any_element()
    }

    /// The create and cancel buttons at the foot of the add card.
    fn add_actions(&self, id: &str, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let owned = id.to_string();
        let create = div()
            .id(SharedString::from("add-create"))
            .debug_selector(|| "add-create".to_string())
            .flex()
            .items_center()
            .justify_center()
            .h(px(36.0))
            .px(px(14.0))
            .rounded(px(8.0))
            .bg(rgb(theme::solid_fill()))
            .cursor_pointer()
            .child(txt(lang.tr("settings.create"), 14.0, theme::solid_ink()))
            .on_click(cx.listener({
                let owned = owned.clone();
                move |this, _event, _window, cx| {
                    this.create_provider(&owned, cx);
                }
            }))
            .into_any_element();
        let cancel = div()
            .id(SharedString::from("add-cancel"))
            .debug_selector(|| "add-cancel".to_string())
            .flex()
            .items_center()
            .justify_center()
            .h(px(36.0))
            .px(px(14.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(theme::border()))
            .cursor_pointer()
            .child(txt(lang.tr("settings.cancel"), 14.0, theme::text()))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.models_add_open = false;
                this.catalogue_choice = None;
                this.catalogue_open = false;
                this.add_key_vault = None;
                cx.notify();
            }))
            .into_any_element();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(create)
            .child(cancel)
            .into_any_element()
    }

    /// Commit the add card, on the route it is showing.
    pub(crate) fn create_provider(&mut self, id: &str, cx: &mut Context<Self>) {
        let route = self.models_add_route;
        let base_url = self.add_base_url.read(cx).value().trim().to_string();
        let named = self.add_display.read(cx).value().trim().to_string();
        if named.is_empty() {
            cx.notify();
            return;
        }
        let vault_entry = self.add_key_vault.clone();
        let outcome = match route {
            ModelsAddRoute::Catalogue => self.state.add_shipped_provider(id),
            ModelsAddRoute::Custom => self.state.add_custom_provider(id, &named, &base_url, &[]),
        };
        self.state.provider_refusal = outcome.err().map(|refusal| refusal.key());
        if outcome.is_ok() {
            if let Some(entry) = vault_entry.as_deref() {
                self.state.set_provider_api_key_vault(id, Some(entry));
            }
            if route == ModelsAddRoute::Catalogue {
                self.state.set_provider_name(id, &named);
            } else {
                // The card's segments are the provider's protocol; an untouched
                // choice falls back to the default the tree speaks.
                let mode = self
                    .add_api_mode
                    .clone()
                    .unwrap_or_else(|| crate::settings::provider::DEFAULT_PROTOCOL.to_string());
                self.state.draft_mut().global.set_family_protocol(id, &mode);
            }
            self.models_add_open = false;
            self.catalogue_choice = None;
            self.catalogue_open = false;
            self.add_key_vault = None;
            self.add_api_mode = None;
        }
        cx.notify();
    }

    /// A taken id hands the typed connection to the provider that owns it.
    pub(crate) fn edit_taken_provider(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let typed_url = self.add_base_url.read(cx).value().trim().to_string();
        let typed_name = self.add_display.read(cx).value().trim().to_string();
        let typed_mode = self.add_api_mode.clone();
        self.models_add_open = false;
        self.catalogue_choice = None;
        self.catalogue_open = false;
        load_provider_into_form(self, id, window, cx);
        if !typed_url.is_empty() {
            set_value(&self.add_base_url, typed_url, window, cx);
        }
        if !typed_name.is_empty() {
            set_value(&self.add_display, typed_name, window, cx);
        }
        if let Some(mode) = typed_mode {
            self.state.draft_mut().global.set_family_protocol(id, &mode);
        }
        cx.notify();
    }

    /// Tools and skills, with a switch each.
    fn section_tools(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let web = self.state.draft().workspace.agent.web_tools_enabled;
        let mut rows: Vec<AnyElement> = vec![
            hairline_bottom(
                div()
                    .py(px(12.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(24.0))
                    .border_color(rgb(theme::border_soft()))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .gap(px(4.0))
                            .min_w_0()
                            .pr(px(48.0))
                            .child(txt(tr(lang, "settings.webToolsTitle"), 14.0, theme::text()))
                            .child(txt(
                                tr(lang, "settings.webToolsDescription"),
                                12.0,
                                theme::faint(),
                            )),
                    )
                    .child({
                        let target = section_index("web-search");
                        self.models_link(
                            "settings-web-search-open".to_string(),
                            tr(lang, "settings.webSearchOpen"),
                        )
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                if let Some(section) = target {
                                    this.state.settings_section = section;
                                    cx.notify();
                                }
                            },
                        ))
                    })
                    .child(self.switch("settings-web-tools", web, true, web_tools_action, cx)),
            )
            .into_any_element(),
        ];
        let query = self.tools_search.read(cx).value().to_string();
        rows.push(
            div()
                .mb(px(8.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .bg(rgb(theme::new_session_fill()))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .debug_selector(|| "tools-search".to_string())
                .child(Input::new(&self.tools_search).appearance(false))
                .into_any_element(),
        );
        let effective = self.state.draft().effective();
        let allowed: std::collections::HashSet<&str> = effective
            .enabled_skills()
            .map(|skill| skill.name.as_str())
            .collect();
        let mut caps: Vec<crate::caps::CapInfo> = self
            .caps
            .iter()
            .filter(|cap| {
                cap.category == "tool"
                    || !effective.skills.iter().any(|skill| skill.name == cap.name)
            })
            .cloned()
            .collect();
        caps.extend(
            effective
                .skills
                .iter()
                .filter(|skill| !skill.enabled || allowed.contains(skill.name.as_str()))
                .map(|skill| crate::caps::CapInfo {
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    category: "skill".to_string(),
                }),
        );
        caps.sort_by(|a, b| a.category.cmp(&b.category).then(a.name.cmp(&b.name)));
        let matching = caps.iter().filter(|cap| cap_matches(&query, cap)).count();
        if caps.is_empty() {
            rows.push(
                txt(tr(lang, "settings.empty"), 13.0, theme::muted())
                    .pt(px(10.0))
                    .into_any_element(),
            );
        } else if matching == 0 {
            rows.push(
                div()
                    .debug_selector(|| "tools-no-matches".to_string())
                    .pt(px(10.0))
                    .child(txt(
                        tr(lang, "settings.toolsNoMatches"),
                        13.0,
                        theme::muted(),
                    ))
                    .into_any_element(),
            );
        }
        for (index, cap) in caps
            .iter()
            .enumerate()
            .filter(|(_, cap)| cap_matches(&query, cap))
        {
            let name = cap.name.clone();
            let category = cap.category.clone();
            let description = cap.description.clone();
            let off = if category == "skill" {
                self.state
                    .draft()
                    .workspace
                    .disabled
                    .skills
                    .iter()
                    .any(|s| s == &name)
            } else {
                self.state
                    .draft()
                    .workspace
                    .disabled
                    .tools
                    .iter()
                    .any(|t| t == &name)
            };
            let is_skill = category == "skill";
            rows.push(
                div()
                    .id(SharedString::from(format!("cap-{index}")))
                    .debug_selector(move || format!("cap-{index}"))
                    .py(px(8.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .border_b_1()
                    .border_color(rgb(theme::border_soft()))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::hover())))
                    .child(
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(rgb(if off {
                                theme::border()
                            } else {
                                theme::accent()
                            }))
                            .bg(rgb(if off { theme::page() } else { theme::accent() }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(if off {
                                div().into_any_element()
                            } else {
                                icon(IconName::Check, 11.0, theme::page()).into_any_element()
                            }),
                    )
                    .child(txt(name.clone(), 13.0, theme::text()).w(px(150.0)))
                    .child(
                        div()
                            .w(px(52.0))
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(rgb(theme::new_session_fill()))
                            .child(txt(category, 11.0, theme::muted())),
                    )
                    .child(txt(description, 12.0, theme::faint()).flex_1())
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if is_skill {
                            this.toggle_skill(&name, cx);
                        } else {
                            this.state.toggle_tool_off(&name);
                            cx.notify();
                        }
                    }))
                    .into_any_element(),
            );
        }
        // The Tools pane lists the same skills, so its switches share the same
        // immediate write and the same refusal surface.
        if let Some(error) = &self.skills_save_error {
            rows.insert(
                0,
                div()
                    .debug_selector(|| "skills-save-error".to_string())
                    .child(self.market_banner(tr_args(
                        lang,
                        "settings.skillsSaveError",
                        &[("error", error.clone())],
                    )))
                    .into_any_element(),
            );
        }
        ("settings.tools", "settings.toolsHint", rows)
    }

    /// Web search: the local tool the model calls.
    fn section_web_search(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let web = self.state.draft().workspace.agent.web_tools_enabled;
        let configured = self.state.vault.contains(crate::vault::WEB_SEARCH_KEY);
        let mut rows: Vec<AnyElement> = vec![
            hairline_bottom(
                div()
                    .py(px(12.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(24.0))
                    .border_color(rgb(theme::border_soft()))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .gap(px(4.0))
                            .min_w_0()
                            .pr(px(48.0))
                            .child(txt(tr(lang, "settings.webToolsTitle"), 14.0, theme::text()))
                            .child(txt(
                                tr(lang, "settings.webSearchToggleHint"),
                                12.0,
                                theme::faint(),
                            )),
                    )
                    .child(self.switch(
                        "settings-web-search-enabled",
                        web,
                        true,
                        web_tools_action,
                        cx,
                    )),
            )
            .into_any_element(),
        ];
        // The endpoint and the budget: two plain fields, with the shipped
        // default they reset to.
        rows.push(self.input_row(
            "settings.webSearchBaseUrl",
            None,
            &self.settings_inputs.web_search_base,
            Field::WebSearchBase,
            cx,
        ));
        let draft = self.state.draft();
        let method = draft.global.web_search.method.trim().to_ascii_lowercase();
        rows.push(self.select_row(
            SelectRow {
                id: "set-web-search-method",
                title: "settings.webSearchMethod",
                desc: Some("settings.webSearchMethodHint"),
                current: method,
                options: vec![
                    ("post", String::from("POST (JSON body)")),
                    ("get", String::from("GET (query string)")),
                ],
                action: web_search_method_action,
            },
            cx,
        ));
        rows.push(self.input_row(
            "settings.webSearchResults",
            None,
            &self.settings_inputs.web_search_results,
            Field::WebSearchResults,
            cx,
        ));
        // The key: a masked field and its own save press, with the vault's
        // state beside them so a locked vault is explained rather than silent.
        let key_input = self.settings_inputs.web_search_key.clone();
        let unlocked = self.state.vault.is_unlocked();
        let key_row = hairline_bottom(
            div()
                .debug_selector(|| "field-settings.webSearchKey".to_string())
                .py(px(12.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .border_color(rgb(theme::border_soft()))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            txt(tr(lang, "settings.webSearchKey"), 13.0, theme::text())
                                .font_weight(FontWeight::MEDIUM)
                                .flex_1()
                                .min_w_0(),
                        )
                        .child(txt(
                            tr(
                                lang,
                                if configured {
                                    "settings.webSearchKeySet"
                                } else {
                                    "settings.webSearchKeyMissing"
                                },
                            ),
                            12.0,
                            if configured {
                                theme::success()
                            } else {
                                theme::warn()
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(hairline_all(
                            div()
                                .debug_selector(|| "field-web-search-key".to_string())
                                .min_h(px(34.0))
                                .rounded(px(12.0))
                                .px(px(12.0))
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .bg(rgb(theme::new_session_fill()))
                                .border_color(rgb(theme::border()))
                                .child(
                                    Input::new(&key_input)
                                        .appearance(false)
                                        .content_type(InputContentType::Password)
                                        .mask_toggle(),
                                ),
                        ))
                        .child(
                            div()
                                .id("web-search-key-save")
                                .debug_selector(|| "web-search-key-save".to_string())
                                .h(px(34.0))
                                .px(px(14.0))
                                .rounded(px(12.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .when(!unlocked, |button| button.opacity(0.5))
                                .border_1()
                                .border_color(rgb(theme::border()))
                                .bg(rgb(theme::page()))
                                .hover(|style| style.opacity(0.9))
                                .child(txt(
                                    tr(lang, "settings.webSearchKeySave"),
                                    13.0,
                                    theme::text(),
                                ))
                                .on_click(cx.listener(|this, _event, window, cx| {
                                    this.web_search_key_save(window, cx)
                                })),
                        ),
                ),
        )
        .into_any_element();
        rows.push(key_row);
        rows.push(self.settings_note("settings.webSearchNotice", false));
        if let Some(error) = self.web_search_key_error {
            rows.insert(
                0,
                div()
                    .debug_selector(|| "web-search-key-error".to_string())
                    .child(self.market_banner(tr(lang, error)))
                    .into_any_element(),
            );
        }
        ("settings.webToolsTitle", "settings.webSearchHint", rows)
    }

    /// Decision Intelligence: the optional decision provider and policy.
    fn section_decision(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let draft = self.state.draft().global.decision.clone();
        let mut rows: Vec<AnyElement> = vec![
            hairline_bottom(
                div()
                    .debug_selector(|| "settings-decision-enabled-row".to_string())
                    .py(px(12.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(24.0))
                    .border_color(rgb(theme::border_soft()))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .gap(px(4.0))
                            .min_w(px(0.0))
                            .pr(px(48.0))
                            .child(txt(
                                tr(lang, "settings.decisionEnabledTitle"),
                                14.0,
                                theme::text(),
                            ))
                            .child(txt(
                                tr(lang, "settings.decisionEnabledHint"),
                                12.0,
                                theme::faint(),
                            )),
                    )
                    .child(self.switch(
                        "settings-decision-enabled",
                        draft.enabled,
                        true,
                        decision_enabled_action,
                        cx,
                    )),
            )
            .into_any_element(),
            self.select_row(
                SelectRow {
                    id: "set-decision-mode",
                    title: "settings.decisionMode",
                    desc: Some("settings.decisionModeHint"),
                    current: draft.mode.clone(),
                    options: vec![
                        ("shadow", tr(lang, "settings.decisionModeShadow")),
                        ("flagged", tr(lang, "settings.decisionModeFlagged")),
                    ],
                    action: decision_mode_action,
                },
                cx,
            ),
            self.select_row(
                SelectRow {
                    id: "set-decision-provider-kind",
                    title: "settings.decisionProviderKind",
                    desc: Some("settings.decisionProviderKindHint"),
                    current: draft.provider_kind.clone(),
                    options: vec![
                        ("http", tr(lang, "settings.decisionProviderHttp")),
                        ("llm", tr(lang, "settings.decisionProviderLlm")),
                        ("nemotron", tr(lang, "settings.decisionProviderNemotron")),
                        ("systemone", tr(lang, "settings.decisionProviderSystemone")),
                        ("jev", tr(lang, "settings.decisionProviderJev")),
                        (
                            "deterministic",
                            tr(lang, "settings.decisionProviderDeterministic"),
                        ),
                        ("mock", tr(lang, "settings.decisionProviderMock")),
                    ],
                    action: decision_provider_kind_action,
                },
                cx,
            ),
            self.input_row(
                "settings.decisionProviderId",
                Some("settings.decisionProviderIdHint"),
                &self.settings_inputs.decision_provider_id,
                Field::DecisionProviderId,
                cx,
            ),
            self.input_row(
                "settings.decisionUrl",
                Some("settings.decisionUrlHint"),
                &self.settings_inputs.decision_url,
                Field::DecisionUrl,
                cx,
            ),
            self.input_row(
                "settings.decisionApiKeyEnv",
                Some("settings.decisionApiKeyEnvHint"),
                &self.settings_inputs.decision_api_key_env,
                Field::DecisionApiKeyEnv,
                cx,
            ),
        ];
        let vault_entries: Vec<String> = self
            .state
            .vault
            .entries()
            .map(|list| list.into_iter().map(|entry| entry.name).collect())
            .unwrap_or_default();
        let selected_entry = draft.vault_entry().to_string();
        let shell = cx.entity();
        let entries_for_menu = vault_entries.clone();
        let selected = selected_entry.clone();
        let empty_label = tr(lang, "settings.decisionKeyNone");
        let control = Button::new(SharedString::from("decision-api-key-vault"))
            .ghost()
            .h(px(36.0))
            .px(px(14.0))
            .rounded(px(12.0))
            .flex()
            .items_center()
            .gap(px(12.0))
            .bg(rgb(theme::selected_row()))
            .cursor_pointer()
            .child(txt(selected_entry.clone(), 14.0, theme::text()))
            .child(icon(IconName::ChevronDown, 12.0, theme::caption()))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let mut menu = menu.min_w(px(240.0));
                if entries_for_menu.is_empty() {
                    return menu.item(PopupMenuItem::new(empty_label.clone()));
                }
                for entry in entries_for_menu.iter() {
                    let pick = shell.clone();
                    let value = entry.clone();
                    let name = entry.clone();
                    menu = menu.item(
                        PopupMenuItem::new(name)
                            .checked(selected == *entry)
                            .on_click(move |_, _, cx| {
                                pick.update(cx, |this, cx| {
                                    this.state.draft_mut().global.decision.api_key_vault =
                                        value.clone();
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            });
        rows.push(self.preference_row(
            "settings.decisionApiKey",
            Some("settings.decisionApiKeySelectHint"),
            control,
        ));
        rows.push(self.input_row(
            "settings.decisionModelId",
            Some("settings.decisionModelIdHint"),
            &self.settings_inputs.decision_model_id,
            Field::DecisionModelId,
            cx,
        ));
        rows.push(self.input_row(
            "settings.decisionModelVersion",
            Some("settings.decisionModelVersionHint"),
            &self.settings_inputs.decision_model_version,
            Field::DecisionModelVersion,
            cx,
        ));
        rows.push(self.input_row(
            "settings.decisionTimeout",
            Some("settings.decisionTimeoutHint"),
            &self.settings_inputs.decision_timeout,
            Field::DecisionTimeout,
            cx,
        ));
        rows.push(self.input_row(
            "settings.decisionPreference",
            Some("settings.decisionPreferenceHint"),
            &self.settings_inputs.decision_preference,
            Field::DecisionPreference,
            cx,
        ));
        rows.push(self.input_row(
            "settings.decisionContracts",
            Some("settings.decisionContractsHint"),
            &self.settings_inputs.decision_contracts,
            Field::DecisionContracts,
            cx,
        ));
        rows.push(self.input_row(
            "settings.decisionJournalCapacity",
            Some("settings.decisionJournalCapacityHint"),
            &self.settings_inputs.decision_journal_capacity,
            Field::DecisionJournalCapacity,
            cx,
        ));
        rows.push(
            hairline_bottom(
                div()
                    .debug_selector(|| "settings-decision-journal-inputs-row".to_string())
                    .py(px(12.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(24.0))
                    .border_color(rgb(theme::border_soft()))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .gap(px(4.0))
                            .min_w(px(0.0))
                            .pr(px(48.0))
                            .child(txt(
                                tr(lang, "settings.decisionJournalIncludeInputs"),
                                14.0,
                                theme::text(),
                            ))
                            .child(txt(
                                tr(lang, "settings.decisionJournalIncludeInputsHint"),
                                12.0,
                                theme::faint(),
                            )),
                    )
                    .child(self.switch(
                        "settings-decision-journal-include-inputs",
                        draft.journal.include_inputs,
                        true,
                        decision_journal_inputs_action,
                        cx,
                    )),
            )
            .into_any_element(),
        );
        rows.push(self.input_row(
            "settings.decisionJournalMaxChars",
            Some("settings.decisionJournalMaxCharsHint"),
            &self.settings_inputs.decision_journal_max_chars,
            Field::DecisionJournalMaxChars,
            cx,
        ));
        rows.push(self.input_row(
            "settings.decisionRouterDeadline",
            Some("settings.decisionRouterDeadlineHint"),
            &self.settings_inputs.decision_router_deadline,
            Field::DecisionRouterDeadline,
            cx,
        ));
        rows.push(self.input_row(
            "settings.decisionRouterAttempts",
            Some("settings.decisionRouterAttemptsHint"),
            &self.settings_inputs.decision_router_attempts,
            Field::DecisionRouterAttempts,
            cx,
        ));
        rows.push(self.settings_note("settings.decisionNotice", false));
        ("settings.decision", "settings.decisionHint", rows)
    }

    /// Agent loop: what a turn is bounded by.
    fn section_agent_loop(
        &self,
        cx: &mut Context<Shell>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let mut rows = vec![
            // The wait one model request gets is the loop's own bound: the
            // engine's ceiling and the vendor's wire guard are this number.
            self.input_row(
                "settings.llmTimeout",
                Some("settings.llmTimeoutHint"),
                &self.settings_inputs.llm_timeout,
                Field::LlmTimeout,
                cx,
            ),
            self.input_row(
                "settings.temperatureTitle",
                Some("settings.temperatureHint"),
                &self.settings_inputs.temperature,
                Field::Temperature,
                cx,
            ),
            self.input_row(
                "settings.maxOutputTokens",
                Some("settings.maxOutputTokensHint"),
                &self.settings_inputs.max_tokens,
                Field::MaxTokens,
                cx,
            ),
            self.input_row(
                "settings.retriesTitle",
                Some("settings.retriesHint"),
                &self.settings_inputs.retries,
                Field::Retries,
                cx,
            ),
            self.input_row(
                "settings.verifyCommand",
                Some("settings.verifyCommandHint"),
                &self.settings_inputs.verify_command,
                Field::VerifyCommand,
                cx,
            ),
            {
                let on = self.state.draft().workspace.agent.memory_enabled;
                self.preference_row(
                    "settings.memoryTitle",
                    None,
                    self.switch("settings-memory", on, true, memory_action, cx),
                )
            },
            {
                // Capture is the write half of memory: it commits at the
                // completed-turn boundary, so it needs the store to exist.
                let memory_on = self.state.draft().workspace.agent.memory_enabled;
                let on = self.state.draft().workspace.agent.memory_capture;
                self.preference_row(
                    "settings.memoryCaptureTitle",
                    Some("settings.memoryCaptureHelp"),
                    self.switch(
                        "settings-memory-capture",
                        on,
                        memory_on,
                        memory_capture_action,
                        cx,
                    ),
                )
            },
            {
                let on = self.state.draft().workspace.agent.parallel_tool_calls;
                self.preference_row(
                    "settings.parallelToolCalls",
                    Some("settings.parallelToolCallsHint"),
                    self.switch(
                        "parallel-tool-calls",
                        on,
                        true,
                        |shell, next, cx| {
                            shell.state.set_parallel_tool_calls(next);
                            cx.notify();
                        },
                        cx,
                    ),
                )
            },
            {
                let current = crate::settings::workspace::generation_policy_mode(
                    &self.state.draft().workspace.agent.generation_policy,
                )
                .map(|mode| mode.as_str().to_string())
                .unwrap_or_else(|| String::from("off"));
                self.select_row(
                    SelectRow {
                        id: "set-generation-policy",
                        title: "settings.generationPolicyTitle",
                        desc: Some("settings.generationPolicyDescription"),
                        current,
                        options: vec![
                            ("off", tr(lang, "settings.generationPolicyOff")),
                            ("observe", tr(lang, "settings.generationPolicyObserve")),
                            ("adaptive", tr(lang, "settings.generationPolicyAdaptive")),
                        ],
                        action: generation_policy_action,
                    },
                    cx,
                )
            },
        ];
        rows.splice(3..3, self.persona_help_rows(cx));
        ("settings.agent-loop", "settings.agentLoopHint", rows)
    }

    /// Shell: the two ceilings the shell tool obeys.
    fn section_shell(
        &self,
        cx: &mut Context<Shell>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let inputs = &self.settings_inputs;
        let rows = vec![self.input_row(
            "settings.shellTimeout",
            None,
            &inputs.shell_timeout,
            Field::ShellTimeout,
            cx,
        )];
        ("settings.shell", "settings.shellHint", rows)
    }

    /// The plugin inventory: every plugin the agent was built from, with the
    /// tools it contributed.
    fn section_plugins(
        &self,
        cx: &mut Context<Shell>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let mut rows: Vec<AnyElement> = Vec::new();
        let query = self.state.plugin_query.clone();
        let visible = self
            .plugins
            .iter()
            .filter(|plugin| crate::state::matches(&query, &plugin.name))
            .count();
        rows.push(
            div()
                .mb(px(8.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .bg(rgb(theme::new_session_fill()))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .child(Input::new(&self.plugin_search).appearance(false))
                .into_any_element(),
        );
        if self.plugins.is_empty() {
            rows.push(
                div()
                    .debug_selector(|| String::from("plugin-none"))
                    .child(txt(
                        tr(self.state.lang, "settings.noPlugins"),
                        13.0,
                        theme::muted(),
                    ))
                    .into_any_element(),
            );
        }
        if visible == 0 && !self.plugins.is_empty() {
            rows.push(
                div()
                    .debug_selector(|| String::from("plugin-empty"))
                    .child(txt(
                        tr(self.state.lang, "settings.noMatchingPlugins"),
                        13.0,
                        theme::muted(),
                    ))
                    .into_any_element(),
            );
        }
        for (index, plugin) in self
            .plugins
            .iter()
            .enumerate()
            .filter(|(_, plugin)| crate::state::matches(&query, &plugin.name))
        {
            let enabled = plugin.enabled;
            let name = plugin.name.clone();
            // A failed installation shows its error, never a healthy roster
            // (issue #328).
            let tools = if let Some(error) = &plugin.error {
                format!("installation failed: {error}")
            } else if enabled {
                plugin.tools.join(", ")
            } else {
                tr(self.state.lang, "settings.pluginDisabled")
            };
            rows.push(
                div()
                    .py(px(8.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .border_b_1()
                    .border_color(rgb(theme::border_soft()))
                    .child(
                        div()
                            .debug_selector(|| format!("plugin-toggle-{index}"))
                            .id(SharedString::from(format!("plugin-toggle-{index}")))
                            .w(px(16.0))
                            .h(px(16.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(rgb(theme::border()))
                            .bg(rgb(theme::page()))
                            .when(enabled, |element| {
                                element
                                    .bg(rgb(theme::accent()))
                                    .border_color(rgb(theme::accent()))
                                    .child(
                                        icon(IconName::Check, 11.0, theme::page())
                                            .into_any_element(),
                                    )
                            })
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.state.toggle_plugin_off(&name);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .debug_selector(|| format!("plugin-{index}"))
                            .child(txt(plugin.name.clone(), 13.0, theme::text())),
                    )
                    .child(txt(tools, 12.0, theme::muted()))
                    .into_any_element(),
            );
        }
        ("settings.plugin-inventory", "settings.pluginListHint", rows)
    }

    /// The declarative extension panels the installed packages offer.
    fn extensions_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let mut strip = div()
            .debug_selector(|| "extensions-tabs".to_string())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(18.0))
            .mb(px(14.0))
            .border_b_1()
            .border_color(rgb(theme::border_soft()));
        for (index, label) in [
            (0usize, tr(lang, "settings.extensionsTabInstalled")),
            (1, tr(lang, "settings.extensionsTabMcp")),
            (2, tr(lang, "settings.extensionsTabSkills")),
            (3, tr(lang, "settings.extensionsTabTheme")),
            (4, tr(lang, "settings.extensionsTabMarket")),
            (5, tr(lang, "settings.extensionsTabTools")),
        ] {
            let selected = self.extensions_tab == index;
            let id = match index {
                1 => "mcp",
                2 => "skills",
                3 => "theme",
                4 => "market",
                5 => "tools",
                _ => "installed",
            };
            strip = strip.child(
                div()
                    .id(SharedString::from(format!("extensions-tab-{id}")))
                    .debug_selector(move || format!("extensions-tab-{id}"))
                    .flex()
                    .items_center()
                    .h(px(32.0))
                    .px(px(2.0))
                    .border_b_2()
                    .border_color(if selected {
                        rgb(theme::accent())
                    } else {
                        rgba(0x00000000)
                    })
                    .cursor_pointer()
                    .child(txt(
                        label,
                        12.0,
                        if selected {
                            theme::text()
                        } else {
                            theme::muted()
                        },
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.extensions_tab = index;
                        if index == 1 {
                            this.plugins_tab = 1;
                        } else if index == 2 {
                            this.plugins_tab = 2;
                        }
                        cx.notify();
                    })),
            );
        }
        strip.into_any_element()
    }

    /// Read the market index from the CLI's checkout, without network access.
    fn load_extension_market(&mut self) {
        if self.extension_market.is_some() || self.extension_market_fetching {
            return;
        }
        let root = crate::extension::store_root(&self.state.settings);
        let url = crate::extension::market::configured_url(&self.state.settings);
        let market = crate::extension::market::GitMarket::open(&root, &url);
        match market.cached() {
            Ok(index) => {
                self.extension_market = Some(index.extensions.clone());
                self.extension_market_error = None;
            }
            Err(error) => {
                self.extension_market = Some(Vec::new());
                self.extension_market_error = Some(error.to_string());
            }
        }
    }

    /// Clone or refresh the Git market off the UI thread.
    fn refresh_extension_market(&mut self, cx: &mut Context<Self>) {
        if self.extension_market_fetching {
            return;
        }
        self.extension_market_fetching = true;
        let root = crate::extension::store_root(&self.state.settings);
        let url = crate::extension::market::configured_url(&self.state.settings);
        let (tx, rx) = async_channel::bounded(1);
        self.state.runner.rt().spawn_blocking(move || {
            let mut market = crate::extension::market::GitMarket::open(&root, &url);
            let result = market.sync().map(|index| index.extensions.clone());
            let _ = tx.send_blocking(result);
        });
        cx.spawn(async move |this, cx| {
            let receive = rx.recv();
            futures::pin_mut!(receive);
            let timer = cx
                .background_executor()
                .timer(std::time::Duration::from_secs(45));
            futures::pin_mut!(timer);
            match futures::future::select(receive, timer).await {
                futures::future::Either::Left((result, _)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.extension_market_fetching = false;
                        match result {
                            Ok(Ok(entries)) => {
                                this.extension_market = Some(entries);
                                this.extension_market_error = None;
                            }
                            Ok(Err(error)) => this.extension_market_error = Some(error.to_string()),
                            Err(_) => {
                                this.extension_market_error =
                                    Some("market channel closed".to_string())
                            }
                        }
                        cx.notify();
                    });
                }
                futures::future::Either::Right((_, _)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.extension_market_fetching = false;
                        this.extension_market_error =
                            Some(tr(this.state.lang, "settings.marketTimeout").to_string());
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// Ask the VS Code marketplace for one search, off the UI thread.
    fn search_vscode_market(&mut self, query: String, cx: &mut Context<Self>) {
        self.extension_market_vscode_pending = Some(query.clone());
        let (tx, rx) = async_channel::bounded(1);
        let searched = query.clone();
        self.state.runner.rt().spawn_blocking(move || {
            let result = crate::extension::vscode_market::search(
                &searched,
                crate::extension::vscode_market::MAX_RESULTS,
            );
            let _ = tx.send_blocking(result);
        });
        cx.spawn(async move |this, cx| {
            let receive = rx.recv();
            futures::pin_mut!(receive);
            let timer = cx
                .background_executor()
                .timer(std::time::Duration::from_secs(45));
            futures::pin_mut!(timer);
            let outcome = match futures::future::select(receive, timer).await {
                futures::future::Either::Left((result, _)) => {
                    result.map_err(|_| "market channel closed".to_string())
                }
                futures::future::Either::Right((_, _)) => Err("timeout".to_string()),
            };
            let answered = query.clone();
            let _ = this.update(cx, |this, cx| {
                // A newer keystroke owns the pane: an answer for text the
                // field no longer holds is dropped, not shown.
                if this.extension_market_vscode_pending.as_deref() != Some(answered.as_str()) {
                    return;
                }
                this.extension_market_vscode_pending = None;
                this.extension_market_vscode_answered = Some(answered);
                match outcome {
                    Ok(Ok(entries)) => {
                        this.extension_market_vscode = Some(entries);
                        this.extension_market_error = None;
                    }
                    Ok(Err(error)) => this.extension_market_error = Some(error.to_string()),
                    Err(reason) => {
                        this.extension_market_error = Some(if reason == "timeout" {
                            tr(this.state.lang, "settings.marketTimeout").to_string()
                        } else {
                            reason
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Persist the editable Git market URL and reload the market.
    fn apply_extension_market_url(&mut self, cx: &mut Context<Self>) {
        let typed = self
            .extension_market_url_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let configured =
            if typed.is_empty() || typed == crate::extension::market::DEFAULT_GIT_MARKET {
                String::new()
            } else {
                typed
            };
        self.state.settings.global.extension_market_url = configured.clone();
        self.state.draft_mut().global.extension_market_url = configured;
        if let Err(error) = self.state.settings.save_global() {
            self.extension_market_error = Some(format!("saving market source: {error}"));
            cx.notify();
            return;
        }
        self.extension_market = None;
        self.extension_market_error = None;
        self.refresh_extension_market(cx);
    }

    /// Install one advertised version of a market entry off the UI thread.
    fn install_extension_market(&mut self, id: String, version: String, cx: &mut Context<Self>) {
        if self.extension_market_installing.is_some() {
            return;
        }
        self.extension_market_installing = Some((id.clone(), version.clone()));
        self.extension_market_error = None;
        self.extension_market_download.reset();
        cx.notify();
        // A VS Code marketplace row installs the archive the gallery named; a
        // Git market row installs from the checkout its index points at.
        let vsix = self
            .extension_market_vscode
            .iter()
            .flatten()
            .find(|entry| entry.id == id && entry.version == version)
            .and_then(|entry| entry.vsix.clone());
        let root = crate::extension::store_root(&self.state.settings);
        let url = crate::extension::market::configured_url(&self.state.settings);
        let progress = self.extension_market_download.clone();
        let (tx, rx) = async_channel::bounded(1);
        self.state.runner.rt().spawn_blocking(move || {
            let store = ferris_sdk::package::ExtensionStore::open(&root);
            let result = store.map_err(|error| error.to_string()).and_then(|store| {
                if let Some(vsix) = vsix {
                    let entry = crate::extension::market::MarketEntry {
                        id: id.clone(),
                        name: String::new(),
                        version: version.clone(),
                        description: String::new(),
                        path: String::new(),
                        hash: None,
                        kind: Some(crate::extension::market::MarketKind::Vscode),
                        vsix: Some(vsix),
                    };
                    return crate::extension::vscode_market::install(
                        &store,
                        &entry,
                        &mut |received, total| progress.report(received, total),
                    )
                    .map(|package| package.id().to_string())
                    .map_err(|error| error.to_string());
                }
                let market = crate::extension::market::GitMarket::open(&root, &url);
                let index = market.cached().map_err(|error| error.to_string())?;
                // The version is pinned, not resolved to the newest: the row
                // the reader pressed names exactly which release to install.
                let entry = index
                    .entry(&id, &version)
                    .ok_or_else(|| format!("{id} {version} is not in the cached market"))?;
                market
                    .install(&store, entry)
                    .map(|package| package.id().to_string())
                    .map_err(|error| error.to_string())
            });
            let _ = tx.send_blocking(result);
        });
        cx.spawn(async move |this, cx| {
            // The installing label names how much of the archive has arrived,
            // so the pane repaints while the install runs: a slow download has
            // to be visibly moving rather than looking hung. A backstop deadline
            // frees the label even if the work never reports back.
            let receive = rx.recv();
            futures::pin_mut!(receive);
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_secs(INSTALL_DEADLINE_SECS);
            let result = loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break Err("timeout".to_string());
                }
                let tick = cx
                    .background_executor()
                    .timer(remaining.min(std::time::Duration::from_millis(250)));
                futures::pin_mut!(tick);
                match futures::future::select(receive.as_mut(), tick).await {
                    futures::future::Either::Left((result, _)) => {
                        break result.map_err(|_| "market channel closed".to_string());
                    }
                    futures::future::Either::Right((_, _)) => {
                        let _ = this.update(cx, |_, cx| cx.notify());
                    }
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.extension_market_installing = None;
                this.extension_market_download.reset();
                match result {
                    Ok(Ok(_)) => {
                        this.extension_market_error = None;
                        this.state
                            .notice(tr(this.state.lang, "settings.extensionInstalled").to_string());
                        this.refresh_extension_surfaces(cx);
                    }
                    Ok(Err(error)) => this.extension_market_error = Some(error),
                    Err(reason) if reason == "timeout" => {
                        this.extension_market_error = Some(
                            tr(this.state.lang, "settings.extensionInstallTimeout").to_string(),
                        )
                    }
                    Err(error) => this.extension_market_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The install button's label: the installing text while a download runs,
    /// with how far the archive has got once the server has sent something.
    fn extension_install_label(&self, lang: Lang) -> String {
        let label = tr(lang, "settings.marketInstalling");
        let (received, total) = self.extension_market_download.read();
        if received == 0 {
            return label.to_string();
        }
        let mib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
        match total {
            Some(total) => format!("{label} {:.1}/{:.1} MB", mib(received), mib(total)),
            None => format!("{label} {:.1} MB", mib(received)),
        }
    }

    /// Switch an extension to one of its other installed versions.
    fn activate_extension_version(&mut self, id: String, version: String, cx: &mut Context<Self>) {
        let settings = self.state.settings.clone();
        let workspace = {
            let root = settings.active_workspace_root();
            (!root.is_empty()).then(|| std::path::PathBuf::from(root))
        };
        match crate::extension::activate(&settings, workspace.as_deref(), &id, &version) {
            Ok(()) => {
                self.state.notice(tr_args(
                    self.state.lang,
                    "settings.extensionVersionActivated",
                    &[("version", version.clone())],
                ));
                self.refresh_extension_surfaces(cx);
            }
            Err(error) => self.state.notice(error),
        }
        cx.notify();
    }

    /// The Market tab's source switch: BSH's own Git market or the VS Code
    /// marketplace. Only the chosen provider is listed, so a search never
    /// mixes an index row with a gallery row.
    fn extension_market_source_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let mut strip = div()
            .debug_selector(|| "extension-market-sources".to_string())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(18.0))
            .mb(px(12.0))
            .border_b_1()
            .border_color(rgb(theme::border_soft()));
        for (index, id, label) in [
            (0usize, "bsh", tr(lang, "settings.marketTabBsh")),
            (1, "vscode", tr(lang, "settings.marketTabVscode")),
        ] {
            let selected = self.extension_market_tab == index;
            let selector = format!("extension-market-tab-{id}");
            strip = strip.child(
                div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector.clone())
                    .flex()
                    .items_center()
                    .h(px(32.0))
                    .px(px(2.0))
                    .border_b_2()
                    .border_color(if selected {
                        rgb(theme::accent())
                    } else {
                        rgba(0x00000000)
                    })
                    .cursor_pointer()
                    .child(txt(
                        label,
                        12.0,
                        if selected {
                            theme::text()
                        } else {
                            theme::muted()
                        },
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if this.extension_market_tab != index {
                            this.extension_market_tab = index;
                            // An error from the provider being left belongs to
                            // that pane, not the one being opened.
                            this.extension_market_error = None;
                        }
                        cx.notify();
                    })),
            );
        }
        strip.into_any_element()
    }

    fn extension_market_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.load_extension_market();
        let lang = self.state.lang;
        let query = self.extension_market_search.read(cx).value().to_string();
        // The VS Code marketplace searches on its own server, so only a new
        // search text asks it again; the answer is kept under the text that
        // earned it. Only its own tab asks: the native tab reads the local Git
        // index and never waits on the gallery.
        let gallery_query = query.trim().to_string();
        let vscode_tab = self.extension_market_tab == 1;
        if vscode_tab
            && !gallery_query.is_empty()
            && self.extension_market_vscode_answered.as_deref() != Some(gallery_query.as_str())
            && self.extension_market_vscode_pending.as_deref() != Some(gallery_query.as_str())
        {
            self.search_vscode_market(gallery_query.clone(), cx);
        }
        let statuses = self.extension_statuses.clone().unwrap_or_default();
        let mut rows = Vec::new();
        rows.push(self.extension_market_source_tabs(cx));
        if vscode_tab {
            // The gallery URL is fixed, so this row names the provider and
            // offers only a re-ask of the current search.
            rows.push(
                div()
                    .mb(px(12.0))
                    .debug_selector(|| "extension-market-vscode-source".to_string())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(30.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .px(px(10.0))
                            .rounded(px(8.0))
                            .bg(rgb(theme::new_session_fill()))
                            .child(icon(IconName::Globe, 12.0, theme::faint()))
                            .child(txt(
                                crate::extension::vscode_market::MARKET_URL.to_string(),
                                12.0,
                                theme::muted(),
                            )),
                    )
                    .child(
                        div()
                            .id("extension-market-vscode-refresh")
                            .debug_selector(|| "extension-market-vscode-refresh".to_string())
                            .h(px(30.0))
                            .px(px(12.0))
                            .rounded(px(8.0))
                            .bg(rgb(theme::new_session_fill()))
                            .cursor_pointer()
                            .child(txt(tr(lang, "settings.marketRefresh"), 12.0, theme::text()))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                // Dropping the cached answer makes the next
                                // frame ask the gallery again for this text.
                                this.extension_market_vscode_answered = None;
                                this.extension_market_vscode_pending = None;
                                this.extension_market_error = None;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        } else {
            let refresh = div()
                .id("extension-market-refresh")
                .debug_selector(|| "extension-market-refresh".to_string())
                .h(px(30.0))
                .px(px(12.0))
                .rounded(px(8.0))
                .bg(rgb(theme::new_session_fill()))
                .cursor_pointer()
                .child(txt(tr(lang, "settings.marketRefresh"), 12.0, theme::text()))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.refresh_extension_market(cx);
                }));
            let apply = div()
                .id("extension-market-apply")
                .debug_selector(|| "extension-market-apply".to_string())
                .h(px(30.0))
                .px(px(12.0))
                .rounded(px(8.0))
                .bg(rgb(theme::accent()))
                .cursor_pointer()
                .child(txt(tr(lang, "settings.marketApply"), 12.0, theme::page()))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.apply_extension_market_url(cx);
                }));
            rows.push(
                div()
                    .mb(px(12.0))
                    .debug_selector(|| "extension-market-url".to_string())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(30.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .px(px(10.0))
                            .rounded(px(8.0))
                            .bg(rgb(theme::new_session_fill()))
                            .child(icon(IconName::Globe, 12.0, theme::faint()))
                            .child(Input::new(&self.extension_market_url_input).appearance(false)),
                    )
                    .child(apply)
                    .child(refresh)
                    .into_any_element(),
            );
        }
        if let Some(error) = &self.extension_market_error {
            rows.push(
                txt(error.clone(), 11.0, theme::error())
                    .mb(px(8.0))
                    .into_any_element(),
            );
        }
        if !vscode_tab && self.extension_market_fetching {
            rows.push(
                txt(tr(lang, "settings.marketLoading"), 12.0, theme::muted())
                    .mb(px(8.0))
                    .into_any_element(),
            );
        }
        let gallery_pending = vscode_tab
            && self
                .extension_market_vscode_pending
                .as_deref()
                .is_some_and(|pending| pending == gallery_query);
        if gallery_pending {
            rows.push(
                txt(
                    tr(lang, "settings.marketVscodeSearching"),
                    12.0,
                    theme::muted(),
                )
                .mb(px(8.0))
                .into_any_element(),
            );
        }
        rows.push(
            div()
                .mb(px(8.0))
                .debug_selector(|| "extension-market-search".to_string())
                .child(self.extension_market_search_field(cx))
                .into_any_element(),
        );
        let entries: Vec<_> = if vscode_tab {
            // The gallery already matched its own answer, so its rows are the
            // answer to this exact text and nothing else joins them.
            if !gallery_query.is_empty()
                && self.extension_market_vscode_answered.as_deref() == Some(gallery_query.as_str())
            {
                self.extension_market_vscode.clone().unwrap_or_default()
            } else {
                Vec::new()
            }
        } else {
            self.extension_market
                .clone()
                .unwrap_or_default()
                .into_iter()
                .filter(|entry| {
                    crate::state::matches(&query, &entry.name)
                        || crate::state::matches(&query, &entry.id)
                        || crate::state::matches(&query, &entry.description)
                })
                .collect()
        };
        let idle = if vscode_tab {
            gallery_pending
        } else {
            self.extension_market_fetching
        };
        if entries.is_empty() && !idle {
            // A search that matches nothing is not the same fact as a provider
            // that advertised nothing, so the two states keep their own wording.
            let key = if vscode_tab {
                if gallery_query.is_empty() {
                    "settings.marketVscodeIdle"
                } else {
                    "settings.marketNoMatches"
                }
            } else if query.trim().is_empty() {
                "settings.marketGitEmpty"
            } else {
                "settings.marketNoMatches"
            };
            rows.push(
                div()
                    .debug_selector(move || format!("extension-market-empty-{key}"))
                    .child(txt(tr(lang, key), 12.0, theme::muted()))
                    .into_any_element(),
            );
        }
        for group in crate::extension::market::group_by_id(&entries) {
            let first = &group[0];
            let id = first.id.clone();
            let name = first.name.clone();
            let description = first.description.clone();
            let status = statuses.iter().find(|status| status.id == id);
            let installed_versions = status
                .map(|status| status.versions.clone())
                .unwrap_or_default();
            let active = status.map(|status| status.version.clone());
            let choices = crate::extension::market::version_choices(&group, &installed_versions);
            let chosen = crate::extension::market::resolve_version(
                self.extension_market_versions.get(&id).map(String::as_str),
                active.as_deref(),
                &choices,
            )
            .unwrap_or_default();
            let chosen_installed = installed_versions.iter().any(|version| version == &chosen);
            let chosen_active = active.as_deref() == Some(chosen.as_str());
            let installing = self
                .extension_market_installing
                .as_ref()
                .is_some_and(|(pending, version)| pending == &id && version == &chosen);
            // A single-version row states its version as plain text; a row
            // with a choice opens the versions on its own control.
            let version_control = if choices.len() > 1 {
                let shell = cx.entity();
                let pick_id = id.clone();
                let pick_choices = choices.clone();
                let pick_current = chosen.clone();
                // The version is part of the selector so a test (and a
                // debugger) can tell which choice the row is showing.
                let selector = format!("extension-market-version-{id}-{chosen}");
                let debug = selector.clone();
                let trigger = Button::new(SharedString::from(selector))
                    .ghost()
                    .h(px(24.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .rounded(px(7.0))
                    .bg(rgb(theme::new_session_fill()))
                    .cursor_pointer()
                    .child(txt(format!("v{chosen}"), 11.0, theme::text()))
                    .child(icon(IconName::ChevronDown, 10.0, theme::muted()))
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let mut menu = menu.min_w(px(180.0));
                        for version in pick_choices.iter() {
                            let pick = shell.clone();
                            let target = pick_id.clone();
                            let value = version.clone();
                            menu = menu.item(
                                PopupMenuItem::new(format!("v{version}"))
                                    .checked(*version == pick_current)
                                    .on_click(move |_, _window, cx| {
                                        pick.update(cx, |this, cx| {
                                            this.extension_market_versions
                                                .insert(target.clone(), value.clone());
                                            cx.notify();
                                        });
                                    }),
                            );
                        }
                        menu
                    });
                div()
                    .debug_selector(move || debug.clone())
                    .child(trigger)
                    .into_any_element()
            } else {
                txt(format!("v{chosen}"), 11.0, theme::faint()).into_any_element()
            };
            let action = if chosen_installed && chosen_active {
                let id = id.clone();
                let label = if status.is_some_and(|status| status.configured) {
                    tr(lang, "settings.extensionDisable")
                } else {
                    tr(lang, "settings.extensionEnable")
                };
                div()
                    .id(SharedString::from(format!("extension-toggle-{id}")))
                    .debug_selector({
                        let id = id.clone();
                        move || format!("extension-toggle-{id}")
                    })
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(theme::new_session_fill()))
                    .cursor_pointer()
                    .child(txt(label, 11.0, theme::text()))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.toggle_installed_extension(&id, cx);
                        this.refresh_extension_surfaces(cx);
                        cx.notify();
                    }))
                    .into_any_element()
            } else if chosen_installed {
                // The version is on disk but the host resolves another one, so
                // the press is a switch: install refuses an existing version.
                let target_id = id.clone();
                let target_version = chosen.clone();
                let selector = format!("extension-use-{id}-{chosen}");
                div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector.clone())
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(theme::new_session_fill()))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .child(txt(
                        tr(lang, "settings.extensionUseVersion"),
                        11.0,
                        theme::text(),
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.activate_extension_version(
                            target_id.clone(),
                            target_version.clone(),
                            cx,
                        );
                    }))
                    .into_any_element()
            } else {
                let target_id = id.clone();
                let target_version = chosen.clone();
                div()
                    .id(SharedString::from(format!("extension-install-{id}")))
                    .debug_selector({
                        let id = id.clone();
                        move || format!("extension-install-{id}")
                    })
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(theme::accent()))
                    .cursor_pointer()
                    .child(txt(
                        if installing {
                            self.extension_install_label(lang)
                        } else {
                            tr(lang, "settings.extensionInstall").to_string()
                        },
                        11.0,
                        theme::page(),
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.install_extension_market(
                            target_id.clone(),
                            target_version.clone(),
                            cx,
                        );
                    }))
                    .into_any_element()
            };
            let state_label = match status {
                Some(status) if chosen_active => {
                    if status.configured {
                        tr(lang, "settings.extensionEnabled")
                    } else {
                        tr(lang, "settings.extensionDisabled")
                    }
                }
                _ if chosen_installed => tr(lang, "settings.extensionVersionInstalled"),
                _ => tr(lang, "settings.extensionAvailable"),
            };
            rows.push(
                div()
                    .id(SharedString::from(format!("extension-market-{id}")))
                    .debug_selector({
                        let id = id.clone();
                        move || format!("extension-market-{id}")
                    })
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(rgb(theme::border_soft()))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .flex_1()
                            .min_w_0()
                            .child({
                                let mut name_row = div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(txt(name, 13.0, theme::text()));
                                // A VS Code entry wears its kind so the reader
                                // can tell it from a native Ferris package.
                                if let Some(kind) = first.kind {
                                    name_row = name_row.child(
                                        txt(kind.label(), 10.0, theme::faint())
                                            .px(px(6.0))
                                            .rounded(px(5.0))
                                            .bg(rgb(theme::new_session_fill())),
                                    );
                                }
                                name_row.child(version_control)
                            })
                            .child(txt(format!("{id} · {description}"), 11.0, theme::muted()))
                            .child(txt(state_label, 11.0, theme::faint())),
                    )
                    .child(action)
                    .into_any_element(),
            );
        }
        rows
    }

    fn section_extensions(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        if self.extensions_tab == 5 {
            let (_, hint, rows) = self.section_tools(cx);
            return ("settings.extensions", hint, rows);
        }
        if self.extensions_tab == 1 {
            self.plugins_tab = 1;
            let (_, _, rows) = self.section_builtin_plugins(cx);
            return ("settings.extensions", "settings.mcpIntro", rows);
        }
        if self.extensions_tab == 2 {
            self.plugins_tab = 2;
            let (_, _, rows) = self.section_builtin_plugins(cx);
            return ("settings.extensions", "settings.skillsIntro", rows);
        }
        if self.extensions_tab == 4 {
            return (
                "settings.extensions",
                "settings.marketSourceHint",
                self.extension_market_rows(cx),
            );
        }
        let workspace = {
            let root = self.state.settings.active_workspace_root();
            (!root.is_empty()).then(|| std::path::PathBuf::from(root))
        };
        let extension_query = self.extension_search.read(cx).value().to_string();
        let all_statuses = self.extension_statuses.clone().unwrap_or_default();
        let statuses: Vec<_> = all_statuses
            .iter()
            .filter(|status| {
                let hit = |items: &[String]| {
                    items
                        .iter()
                        .any(|item| crate::state::matches(&extension_query, item))
                };
                crate::state::matches(&extension_query, &status.name)
                    || crate::state::matches(&extension_query, &status.id)
                    || hit(&status.tools)
                    || hit(&status.commands)
                    || hit(&status.panels)
                    || hit(&status.skills)
                    || hit(&status.languages)
                    || hit(&status.integrations)
            })
            .cloned()
            .collect();
        let approvals: Vec<(String, String, String)> = statuses
            .iter()
            .filter_map(|status| {
                let program = status.program.clone()?;
                let denied = status
                    .capabilities
                    .iter()
                    .find(|capability| capability.capability == "process.execute")
                    .is_some_and(|capability| !capability.allowed);
                denied.then(|| (status.id.clone(), program, status.name.clone()))
            })
            .collect();
        let approval_settings = self.state.settings.clone();
        let approval_workspace = workspace.clone();
        let mut approval_rows = div().flex().flex_col().gap(px(6.0));
        for (id, program, name) in &approvals {
            let id = id.clone();
            let program = program.clone();
            let label = format!(
                "{} {program}",
                tr(self.state.lang, "settings.approveProcess")
            );
            let settings = approval_settings.clone();
            let workspace = approval_workspace.clone();
            approval_rows = approval_rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(txt(name.clone(), 12.0, theme::text()))
                    .child(
                        Button::new(format!("approve-process-{id}"))
                            .debug_selector({
                                let id = id.clone();
                                move || format!("approve-process-{id}")
                            })
                            .h(px(26.0))
                            .px(px(10.0))
                            .rounded(px(7.0))
                            .bg(rgb(theme::new_session_fill()))
                            .child(txt(label, 12.0, theme::text()))
                            .on_click(cx.listener({
                                move |this, _event, _window, cx| {
                                    match crate::extension::approve_process(
                                        &settings,
                                        workspace.as_deref(),
                                        &id,
                                        &program,
                                    ) {
                                        Ok(()) => {
                                            this.refresh_extension_surfaces(cx);
                                            this.state.notice(
                                                tr(this.state.lang, "settings.processApproved")
                                                    .to_string(),
                                            );
                                        }
                                        Err(error) => this.state.notice(format!(
                                            "{} {error}",
                                            tr(this.state.lang, "settings.processApproveFailed")
                                        )),
                                    }
                                    cx.notify();
                                }
                            })),
                    ),
            );
        }
        let approval_section = (!approvals.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(txt(
                    tr(self.state.lang, "settings.processApprovals"),
                    11.0,
                    theme::muted(),
                ))
                .child(approval_rows)
        });
        let theme_surfaces = self.extension_themes.clone().unwrap_or_default();
        let selected_theme = self.state.draft().global.general.extension_theme.clone();
        let kit_label = tr(self.state.lang, "settings.themeKit").to_string();
        let mut cards: Vec<(Option<String>, String, Vec<u32>)> = vec![(
            None,
            kit_label,
            vec![
                theme::page(),
                theme::sidebar_bg(),
                theme::accent(),
                theme::text(),
                theme::border(),
                theme::new_session_fill(),
            ],
        )];
        for (id, palette) in &theme_surfaces {
            let mut swatches = Vec::new();
            for tokens in [
                &["page"][..],
                &["sidebar_bg", "sidebar"][..],
                &["accent", "primary"][..],
                &["text", "foreground"][..],
                &["border"][..],
                &["new_session_fill", "new-session-fill", "secondary"][..],
            ] {
                if let Some(color) = tokens.iter().find_map(|token| palette.color(token)) {
                    swatches.push(color);
                }
            }
            if swatches.is_empty() {
                swatches.push(theme::new_session_fill());
            }
            let label = if palette.name.is_empty() {
                id.clone()
            } else {
                palette.name.clone()
            };
            cards.push((Some(id.clone()), label, swatches));
        }
        let mut theme_cards = div()
            .debug_selector(|| "extension-theme-cards".to_string())
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(10.0));
        for (choice, label, swatches) in cards {
            let active = selected_theme == choice;
            let id = choice.clone().unwrap_or_else(|| "kit".to_string());
            let selector = format!("extension-theme-card-{id}");
            let click_choice = choice.clone();
            let colors = choice
                .as_ref()
                .and_then(|id| theme_surfaces.get(id))
                .map(|theme| theme.colors.clone());
            let mut strip = div().flex().flex_row().gap(px(4.0)).h(px(30.0));
            for color in &swatches {
                strip = strip.child(div().flex_1().h(px(30.0)).rounded(px(4.0)).bg(rgb(*color)));
            }
            theme_cards = theme_cards.child(
                div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector.clone())
                    .w(px(230.0))
                    .p(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(if active {
                        theme::accent()
                    } else {
                        theme::border_soft()
                    }))
                    .bg(rgb(theme::page()))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        let choice = click_choice.clone();
                        let colors = colors.clone();
                        this.state.draft_mut().global.general.extension_theme = choice;
                        if let Some(mode) = colors.as_ref().and_then(theme::palette_mode) {
                            this.state.draft_mut().global.general.theme_mode = mode.to_string();
                        }
                        match colors {
                            Some(colors) => theme::set_extension_tokens(&colors),
                            None => theme::clear_extension_tokens(),
                        }
                        let mode = this.state.draft().global.general.theme_mode.clone();
                        theme::apply_here(&mode, cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(icon(
                                if choice.is_some() {
                                    IconName::Sparkles
                                } else {
                                    IconName::Sun
                                },
                                13.0,
                                theme::muted(),
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(txt(label, 12.0, theme::text())),
                            )
                            .when(active, |row| {
                                row.child(icon(IconName::Check, 13.0, theme::accent()))
                            }),
                    )
                    .child(strip),
            );
        }
        if self.extensions_tab == 3 {
            return (
                "settings.extensions",
                "settings.extensionsThemeHint",
                vec![theme_cards.into_any_element()],
            );
        }
        let refresh = div()
            .id("extension-panels-refresh")
            .debug_selector(|| "extension-panels-refresh".to_string())
            .h(px(32.0))
            .px(px(12.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .rounded(px(9.0))
            .bg(rgb(theme::new_session_fill()))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(icon(IconName::RefreshCw, 13.0, theme::muted()))
            .child(txt(
                tr(self.state.lang, "settings.extensionsRefresh"),
                12.0,
                theme::text(),
            ))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.refresh_extension_surfaces(cx);
                cx.notify();
            }));
        let mut inventory = div().flex().flex_col().gap(px(6.0));
        if statuses.is_empty() {
            inventory = inventory.child(txt(
                if all_statuses.is_empty() {
                    tr(self.state.lang, "settings.extensionsEmpty")
                } else {
                    tr(self.state.lang, "settings.extensionsNoMatches")
                },
                12.0,
                theme::muted(),
            ));
        }
        for status in &statuses {
            let mut meta = format!(
                "{} · v{} · {} · {}",
                status.id, status.version, status.runtime, status.trust
            );
            if !status.skills.is_empty() {
                meta.push_str(&format!(" · {} skills", status.skills.len()));
            }
            if !status.languages.is_empty() {
                meta.push_str(&format!(" · {} languages", status.languages.len()));
            }
            if !status.integrations.is_empty() {
                meta.push_str(&format!(" · {} integrations", status.integrations.len()));
            }
            let summary = if status.tools.is_empty() {
                tr(self.state.lang, "settings.extensionNoTools").to_string()
            } else {
                status.tools.join(", ")
            };
            let mut detail = div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .flex_1()
                .min_w_0()
                .child(txt(status.name.clone(), 13.0, theme::text()))
                .child(txt(meta, 11.0, theme::muted()))
                .child(txt(summary, 11.0, theme::faint()));
            let mut contributions = Vec::new();
            if !status.skills.is_empty() {
                contributions.push(format!(
                    "{}: {}",
                    tr(self.state.lang, "settings.extensionSkills"),
                    status.skills.join(", ")
                ));
            }
            if !status.languages.is_empty() {
                contributions.push(format!(
                    "{}: {}",
                    tr(self.state.lang, "settings.extensionLanguages"),
                    status.languages.join(", ")
                ));
            }
            if !status.integrations.is_empty() {
                contributions.push(format!(
                    "{}: {}",
                    tr(self.state.lang, "settings.extensionIntegrations"),
                    status.integrations.join(", ")
                ));
            }
            if !contributions.is_empty() {
                detail = detail.child(txt(contributions.join(" · "), 11.0, theme::muted()));
            }
            if let Some(error) = &status.error {
                detail = detail.child(txt(error.clone(), 11.0, theme::error()));
            }
            inventory = inventory.child(
                div()
                    .id(SharedString::from(format!(
                        "extension-status-{}",
                        status.id
                    )))
                    .debug_selector({
                        let id = status.id.clone();
                        move || format!("extension-status-{id}")
                    })
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(rgb(theme::border_soft()))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(detail)
                            .child(txt(
                                status.state.as_str().to_string(),
                                11.0,
                                if status.applied {
                                    theme::success()
                                } else {
                                    theme::warn()
                                },
                            ))
                            .child({
                                let id = status.id.clone();
                                let missing = status
                                    .capabilities
                                    .iter()
                                    .any(|item| item.required && !item.allowed);
                                let settings = self.state.settings.clone();
                                let workspace = {
                                    let root = settings.active_workspace_root();
                                    (!root.is_empty()).then(|| std::path::PathBuf::from(root))
                                };
                                if missing {
                                    div()
                                        .id(SharedString::from(format!(
                                            "extension-grant-{}",
                                            status.id
                                        )))
                                        .debug_selector({
                                            let id = status.id.clone();
                                            move || format!("extension-grant-{id}")
                                        })
                                        .h(px(24.0))
                                        .px(px(9.0))
                                        .rounded(px(7.0))
                                        .bg(rgb(theme::accent()))
                                        .cursor_pointer()
                                        .child(txt(
                                            tr(self.state.lang, "settings.extensionGrant"),
                                            11.0,
                                            theme::page(),
                                        ))
                                        .on_click(cx.listener(move |this, _event, _window, cx| {
                                            match crate::extension::grant_required(
                                                &settings,
                                                workspace.as_deref(),
                                                &id,
                                            ) {
                                                Ok(count) => this.state.notice(format!(
                                                    "{} {count}",
                                                    tr(
                                                        this.state.lang,
                                                        "settings.extensionGranted"
                                                    )
                                                )),
                                                Err(error) => this.state.notice(error.to_string()),
                                            }
                                            this.refresh_extension_surfaces(cx);
                                            cx.notify();
                                        }))
                                        .into_any_element()
                                } else {
                                    div().into_any_element()
                                }
                            })
                            .child({
                                let id = status.id.clone();
                                let enabled = status.configured;
                                div()
                                    .id(SharedString::from(format!(
                                        "extension-status-toggle-{}",
                                        status.id
                                    )))
                                    .debug_selector({
                                        let id = status.id.clone();
                                        move || format!("extension-status-toggle-{id}")
                                    })
                                    .h(px(24.0))
                                    .px(px(9.0))
                                    .rounded(px(7.0))
                                    .bg(rgb(theme::new_session_fill()))
                                    .cursor_pointer()
                                    .child(txt(
                                        if enabled {
                                            tr(self.state.lang, "settings.extensionDisable")
                                        } else {
                                            tr(self.state.lang, "settings.extensionEnable")
                                        },
                                        11.0,
                                        theme::text(),
                                    ))
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        this.toggle_installed_extension(&id, cx);
                                        this.refresh_extension_surfaces(cx);
                                        cx.notify();
                                    }))
                            })
                            .child({
                                if status.source == "builtin" {
                                    div().into_any_element()
                                } else {
                                    let id = status.id.clone();
                                    let settings = self.state.settings.clone();
                                    let workspace = {
                                        let root = settings.active_workspace_root();
                                        (!root.is_empty()).then(|| std::path::PathBuf::from(root))
                                    };
                                    let selector = format!("extension-uninstall-{id}");
                                    div()
                                        .id(SharedString::from(selector.clone()))
                                        .debug_selector(move || selector.clone())
                                        .h(px(24.0))
                                        .px(px(9.0))
                                        .flex()
                                        .items_center()
                                        .rounded(px(7.0))
                                        .bg(rgb(theme::new_session_fill()))
                                        .cursor_pointer()
                                        .hover(|style| style.bg(rgb(theme::hover())))
                                        .child(txt(
                                            tr(self.state.lang, "settings.marketUninstall"),
                                            11.0,
                                            theme::error(),
                                        ))
                                        .on_click(cx.listener(move |this, _event, _window, cx| {
                                            match crate::extension::uninstall(
                                                &settings,
                                                workspace.as_deref(),
                                                &id,
                                                false,
                                            ) {
                                                Ok(()) => {
                                                    this.state.uninstall_extension(&id);
                                                    this.persist_market_change(cx);
                                                    this.refresh_extension_surfaces(cx);
                                                }
                                                Err(error) => this.state.notice(format!(
                                                    "{} {error}",
                                                    tr(
                                                        this.state.lang,
                                                        "settings.extensionUninstallFailed",
                                                    )
                                                )),
                                            }
                                            cx.notify();
                                        }))
                                        .into_any_element()
                                }
                            }),
                    ),
            );
        }
        let inventory = div()
            .debug_selector(|| "extension-inventory".to_string())
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(txt(
                        tr(self.state.lang, "settings.extensionsInstalled"),
                        11.0,
                        theme::muted(),
                    ))
                    .child(
                        div()
                            .w(px(320.0))
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(rgb(theme::new_session_fill()))
                            .border_1()
                            .border_color(rgb(theme::border_soft()))
                            .debug_selector(|| "extension-search".to_string())
                            .child(Input::new(&self.extension_search).appearance(false)),
                    ),
            )
            .child(inventory);

        let mut rows = Vec::new();
        rows.push(div().mb(px(14.0)).child(inventory).into_any_element());
        if let Some(section) = approval_section {
            rows.push(div().mb(px(10.0)).child(section).into_any_element());
        }
        rows.push(div().mb(px(10.0)).child(refresh).into_any_element());
        let surface_rows = crate::extension::host::surface_rows();
        if !surface_rows.is_empty() {
            let mut list = div().flex().flex_col().gap(px(4.0));
            for row in surface_rows {
                let label = format!(
                    "{} · {} · g{} r{} · {}",
                    row.panel_id, row.slot, row.generation, row.revision, row.state
                );
                list = list.child(txt(label, 12.0, theme::muted()));
                if let Some(reason) = row.refused {
                    list = list.child(txt(reason, 11.0, theme::error()));
                }
            }
            rows.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(txt(
                        tr(self.state.lang, "settings.surfaces"),
                        12.0,
                        theme::text(),
                    ))
                    .child(list)
                    .into_any_element(),
            );
        }
        ("settings.extensions", "settings.extensionsHint", rows)
    }

    /// The reference own Automation tasks page.
    fn section_automation(
        &self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let query = self.task_search.read(cx).value().to_string();
        let filter = self.task_filter;
        let now = crate::settings::unix_now();
        let draft = self.state.draft();
        let total = draft.global.schedules.len();
        let tasks: Vec<(String, String, String, bool, String)> = draft
            .global
            .schedules
            .iter()
            .filter(|task| crate::state::matches(&query, &task.name))
            .filter(|task| match filter {
                1 => task.enabled,
                2 => !task.enabled,
                _ => true,
            })
            .map(|task| {
                (
                    task.id.clone(),
                    task.name.clone(),
                    self.cadence_text(task.every_seconds),
                    task.enabled,
                    self.state
                        .draft()
                        .global
                        .next_run(task, now)
                        .map(|at| self.countdown_text(at, now))
                        .unwrap_or_default(),
                )
            })
            .collect();

        let mut rows: Vec<AnyElement> = Vec::new();
        rows.push(
            div()
                .mb(px(8.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .bg(rgb(theme::new_session_fill()))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .child(Input::new(&self.task_search).appearance(false))
                .into_any_element(),
        );

        let mut filters = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .mb(px(10.0));
        for (value, key, id) in [
            (0usize, "task.statusAll", "task-filter-all"),
            (1usize, "task.statusEnabled", "task-filter-enabled"),
            (2usize, "task.statusInactive", "task-filter-inactive"),
        ] {
            let active = filter == value;
            filters = filters.child(
                div()
                    .debug_selector(move || id.to_string())
                    .id(SharedString::from(id))
                    .px(px(10.0))
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(if active {
                        theme::accent()
                    } else {
                        theme::border_soft()
                    }))
                    .cursor_pointer()
                    .child(txt(
                        tr(lang, key),
                        12.0,
                        if active {
                            theme::accent()
                        } else {
                            theme::muted()
                        },
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.task_filter = value;
                        cx.notify();
                    })),
            );
        }
        rows.push(filters.into_any_element());
        rows.push(
            div()
                .mb(px(4.0))
                .child(txt(tr(lang, "task.list"), 12.0, theme::muted()))
                .into_any_element(),
        );

        if total == 0 {
            rows.push(
                div()
                    .debug_selector(|| String::from("task-none"))
                    .child(txt(tr(lang, "task.empty"), 13.0, theme::muted()))
                    .into_any_element(),
            );
        } else if tasks.is_empty() {
            rows.push(
                div()
                    .debug_selector(|| String::from("task-no-matches"))
                    .child(txt(tr(lang, "task.noMatches"), 13.0, theme::muted()))
                    .into_any_element(),
            );
        }

        for (index, (id, name, cadence, enabled, next)) in tasks.iter().enumerate() {
            let toggle_id = id.clone();
            let remove_id = id.clone();
            let detail = if next.is_empty() {
                cadence.clone()
            } else {
                format!("{} · {}{}", cadence, tr(lang, "task.nextPrefix"), next)
            };
            rows.push(
                div()
                    .debug_selector(move || format!("task-{index}"))
                    .mb(px(6.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(theme::border_soft()))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(txt(name.clone(), 13.0, theme::text()))
                    .child(txt(detail, 12.0, theme::muted()))
                    .child(
                        div()
                            .debug_selector({
                                let debug_id = toggle_id.clone();
                                move || format!("task-toggle-{debug_id}")
                            })
                            .id(SharedString::from(format!("task-toggle-{toggle_id}")))
                            .px(px(8.0))
                            .h(px(24.0))
                            .flex()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(rgb(if *enabled {
                                theme::accent()
                            } else {
                                theme::border_soft()
                            }))
                            .cursor_pointer()
                            .child(txt(
                                tr(
                                    lang,
                                    if *enabled {
                                        "task.statusEnabled"
                                    } else {
                                        "task.statusInactive"
                                    },
                                ),
                                12.0,
                                if *enabled {
                                    theme::accent()
                                } else {
                                    theme::muted()
                                },
                            ))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.task_toggle(&toggle_id, cx);
                            })),
                    )
                    .child(
                        div()
                            .debug_selector({
                                let debug_id = remove_id.clone();
                                move || format!("task-delete-{debug_id}")
                            })
                            .id(SharedString::from(format!("task-delete-{remove_id}")))
                            .px(px(8.0))
                            .h(px(24.0))
                            .flex()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(rgb(theme::border_soft()))
                            .cursor_pointer()
                            .child(txt(tr(lang, "task.deleteAction"), 12.0, theme::muted()))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.task_request_delete(&remove_id, cx);
                            })),
                    )
                    .into_any_element(),
            );
        }

        rows.push(
            div()
                .mt(px(14.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(txt(tr(lang, "task.new"), 13.0, theme::text()))
                .child(txt(tr(lang, "task.nameLabel"), 12.0, theme::muted()))
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .bg(rgb(theme::new_session_fill()))
                        .border_1()
                        .border_color(rgb(theme::border_soft()))
                        .child(Input::new(&self.task_name).appearance(false)),
                )
                .child(txt(tr(lang, "task.instructionLabel"), 12.0, theme::muted()))
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .bg(rgb(theme::new_session_fill()))
                        .border_1()
                        .border_color(rgb(theme::border_soft()))
                        .child(Input::new(&self.task_prompt).appearance(false)),
                )
                .child(txt(tr(lang, "task.intervalLabel"), 12.0, theme::muted()))
                .child(
                    div()
                        .w(px(120.0))
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .bg(rgb(theme::new_session_fill()))
                        .border_1()
                        .border_color(rgb(theme::border_soft()))
                        .child(Input::new(&self.task_every).appearance(false)),
                )
                .child(
                    div()
                        .debug_selector(|| String::from("task-create"))
                        .id("task-create")
                        .px(px(10.0))
                        .h(px(26.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.0))
                        .bg(rgb(theme::accent()))
                        .cursor_pointer()
                        .child(txt(tr(lang, "task.new"), 12.0, theme::page()))
                        .on_click(cx.listener(|this, _event, _window, cx| this.task_add(cx))),
                )
                .into_any_element(),
        );
        ("task.title", "", rows)
    }

    pub(crate) fn cadence_text(&self, every_seconds: u64) -> String {
        let lang = self.state.lang;
        if every_seconds == 0 {
            return tr(lang, "task.frequencyOnce");
        }
        let (value, unit) = self.amount_text(every_seconds);
        tr(lang, "task.frequencyEvery")
            .replacen("{value}", &value.to_string(), 1)
            .replacen("{unit}", &unit, 1)
    }

    pub(crate) fn countdown_text(&self, at: u64, now: u64) -> String {
        let lang = self.state.lang;
        if at <= now {
            return tr(lang, "task.dueNow");
        }
        let (value, unit) = self.amount_text(at - now);
        tr(lang, "task.inFuture")
            .replacen("{value}", &value.to_string(), 1)
            .replacen("{unit}", &unit, 1)
    }

    fn amount_text(&self, seconds: u64) -> (u64, String) {
        let lang = self.state.lang;
        let (value, one, other) = if seconds < 60 {
            (seconds, "task.unitSecondOne", "task.unitSecondOther")
        } else if seconds < 3_600 {
            (seconds / 60, "task.unitMinuteOne", "task.unitMinuteOther")
        } else {
            (seconds / 3_600, "task.unitHourOne", "task.unitHourOther")
        };
        let key = if value == 1 { one } else { other };
        (value, tr(lang, key))
    }

    /// Create a task from the pane own fields.
    pub(crate) fn task_add(&mut self, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        let name = self.task_name.read(cx).value().to_string();
        let prompt = self.task_prompt.read(cx).value().to_string();
        let minutes: u64 = self
            .task_every
            .read(cx)
            .value()
            .trim()
            .parse()
            .unwrap_or(30);
        // A task runs in the session on screen, which is a runtime fact; the
        // settings draft carries no session identity.
        let session = self.state.active_id.clone().unwrap_or_default();
        let refusal = self.state.draft_mut().global.add_schedule(
            &name,
            &prompt,
            &session,
            minutes.max(1) * 60,
        );
        if let Err(refusal) = refusal {
            let key = match refusal {
                crate::settings::ScheduleRefusal::Name => "task.invalidTitle",
                crate::settings::ScheduleRefusal::Prompt => "task.invalidPrompt",
                crate::settings::ScheduleRefusal::Id => "task.invalidId",
                crate::settings::ScheduleRefusal::Unknown => "task.unknown",
            };
            let text = tr(lang, key).to_string();
            self.state.notice(text);
        }
        cx.notify();
    }

    /// Flip one task between enabled and inactive.
    pub(crate) fn task_toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        self.state.draft_mut().global.toggle_schedule(id);
        cx.notify();
    }

    /// Delete one task, under the reference own confirmation sentence.
    /// Ask before deleting, the way the reference does: the row control opens a
    /// confirmation instead of removing the task.
    pub(crate) fn task_request_delete(&mut self, id: &str, cx: &mut Context<Self>) {
        self.task_delete = Some(id.to_string());
        cx.notify();
    }

    /// The confirmation own button. A refusal reports the reference own failure
    /// sentence rather than looking like it worked.
    pub(crate) fn task_confirm_delete(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.task_delete.take() {
            let removed = self.state.draft_mut().global.remove_schedule(&id);
            let key = if removed {
                "task.deleted"
            } else {
                "task.deleteFailed"
            };
            let text = tr(self.state.lang, key).to_string();
            self.state.notice(text);
        }
        cx.notify();
    }

    /// Backing out leaves the task in place.
    pub(crate) fn task_cancel_delete(&mut self, cx: &mut Context<Self>) {
        self.task_delete = None;
        cx.notify();
    }
    /// Confirm the gate: the mode is written only now, which is what keeps the
    /// gate from being a second menu. Cancel takes the other path and leaves
    /// the current mode untouched.
    pub(crate) fn permission_confirm_enable(&mut self, cx: &mut Context<Self>) {
        if let Some(permission) = self.permission_confirm.take() {
            self.set_permission(&permission, cx);
        }
        cx.notify();
    }

    /// Backing out leaves the current mode alone.
    pub(crate) fn permission_cancel_confirm(&mut self, cx: &mut Context<Self>) {
        self.permission_confirm = None;
        cx.notify();
    }

    /// Confirm a preset change that would widen what a preset permits.
    pub(crate) fn render_preset_confirm(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let Some(pending) = self.state.pending_preset.as_ref() else {
            return div().into_any_element();
        };
        let (title, description, confirm_label) = match pending.apply {
            crate::state::PresetApply::DisableSandbox => (
                tr(lang, "settings.sandboxOffTitle"),
                sandbox_off_sentence(lang, &pending.facts),
                tr(lang, "settings.sandboxOffConfirm"),
            ),
            crate::state::PresetApply::DisablePresets => (
                tr(lang, "settings.presetsOffTitle"),
                presets_off_sentence(lang, &pending.facts),
                tr(lang, "settings.presetsOffConfirm"),
            ),
            crate::state::PresetApply::Default => (
                tr(lang, "settings.presetRiskTitle"),
                widening_sentence(
                    lang,
                    &self.state.preset_label(&pending.target),
                    &pending.previous,
                    &pending.facts,
                ),
                tr(lang, "settings.presetRiskDefaultConfirm"),
            ),
            crate::state::PresetApply::Save { .. } => (
                tr(lang, "settings.presetRiskTitle"),
                widening_sentence(
                    lang,
                    &self.state.preset_label(&pending.target),
                    &pending.previous,
                    &pending.facts,
                ),
                tr(lang, "settings.presetRiskSaveConfirm"),
            ),
            crate::state::PresetApply::Session(_) => (
                tr(lang, "settings.presetRiskTitle"),
                widening_sentence(
                    lang,
                    &self.state.preset_label(&pending.target),
                    &pending.previous,
                    &pending.facts,
                ),
                tr(lang, "settings.presetRiskConfirm"),
            ),
        };
        div()
            .debug_selector(|| String::from("preset-risk"))
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .bg(rgba(0x0F1115CC))
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .debug_selector(|| String::from("preset-risk-dialog"))
                    .occlude()
                    .w(px(460.0))
                    .p(px(18.0))
                    .rounded(px(12.0))
                    .bg(rgb(theme::page()))
                    .border_1()
                    .border_color(rgb(theme::border_strong()))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(txt(title, 15.0, theme::text()))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(10.0))
                            .child(div().flex_none().mt(px(2.0)).child(icon(
                                IconName::TriangleAlert,
                                14.0,
                                theme::warn(),
                            )))
                            .child(txt(description, 13.0, theme::muted()).flex_1().min_w_0()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("preset-risk-cancel")
                                    .debug_selector(|| String::from("preset-risk-cancel"))
                                    .px(px(16.0))
                                    .h(px(30.0))
                                    .rounded(px(8.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .border_1()
                                    .border_color(rgb(theme::border()))
                                    .hover(|style| style.bg(rgb(theme::hover())))
                                    .child(txt(
                                        tr(lang, "settings.presetRiskCancel"),
                                        13.0,
                                        theme::text(),
                                    ))
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.cancel_preset_widening(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("preset-risk-confirm")
                                    .debug_selector(|| String::from("preset-risk-confirm"))
                                    .px(px(16.0))
                                    .h(px(30.0))
                                    .rounded(px(8.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .bg(rgb(theme::accent()))
                                    .hover(|style| style.opacity(0.9))
                                    .child(txt(confirm_label, 13.0, theme::page()))
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.confirm_preset_widening(cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// Apply the parked widening change (the reader pressed Confirm).
    pub(crate) fn confirm_preset_widening(&mut self, cx: &mut Context<Self>) {
        if self.state.apply_pending_preset() {
            // A saved declaration closes its editor; the draft now holds it.
            self.preset_editor = None;
            self.preset_editor_error = None;
        }
        self.preset_details = None;
        cx.notify();
    }

    /// Drop the parked change: the previous preset stays exactly as it was.
    pub(crate) fn cancel_preset_widening(&mut self, cx: &mut Context<Self>) {
        self.state.cancel_pending_preset();
        cx.notify();
    }

    /// The full-access confirmation, drawn over the settings dialog.
    pub(crate) fn render_permission_confirm(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .bg(rgba(0x0F1115CC))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .debug_selector(|| String::from("permission-confirm-dialog"))
                    .w(px(440.0))
                    .p(px(18.0))
                    .rounded(px(12.0))
                    .bg(rgb(theme::page()))
                    .border_1()
                    .border_color(rgb(theme::border_strong()))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(txt(
                        tr(lang, "permission.confirmTitle"),
                        15.0,
                        theme::text(),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(10.0))
                            .child(div().flex_none().mt(px(2.0)).child(icon(
                                IconName::TriangleAlert,
                                14.0,
                                theme::error(),
                            )))
                            .child(
                                txt(
                                    tr(lang, "permission.confirmDescription"),
                                    14.0,
                                    theme::muted(),
                                )
                                .flex_1()
                                .min_w_0(),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap(px(8.0))
                            .child(self.gate_button(
                                GateButton {
                                    id: "permission-confirm-cancel",
                                    label: tr(lang, "permission.confirmCancel").into(),
                                    primary: false,
                                    min_w: 72.0,
                                    enabled: true,
                                    action: |shell, cx| shell.permission_cancel_confirm(cx),
                                },
                                cx,
                            ))
                            .child(self.gate_button(
                                GateButton {
                                    id: "permission-confirm-enable",
                                    label: tr(lang, "permission.confirmEnable").into(),
                                    primary: true,
                                    min_w: 136.0,
                                    enabled: true,
                                    action: |shell, cx| shell.permission_confirm_enable(cx),
                                },
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    /// One button of the risk gate, at its measured minimum width.
    fn gate_button(&self, gate: GateButton, cx: &mut Context<Self>) -> AnyElement {
        let GateButton {
            id,
            label,
            primary,
            min_w,
            enabled,
            action,
        } = gate;
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .when(!enabled, |button| button.opacity(0.5).cursor_default())
            .when(enabled, |button| button.cursor_pointer())
            .min_w(px(min_w))
            .px(px(16.0))
            .h(px(30.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .border_1()
            .border_color(rgb(if primary {
                theme::accent()
            } else {
                theme::border()
            }))
            .bg(rgb(if primary {
                theme::accent()
            } else {
                theme::page()
            }))
            .when(enabled, |button| {
                button.hover(|s| {
                    s.bg(rgb(if primary {
                        theme::accent()
                    } else {
                        theme::hover()
                    }))
                })
            })
            .child(txt(
                label,
                13.0,
                if primary {
                    theme::page()
                } else {
                    theme::text()
                },
            ))
            .on_click(cx.listener(move |this, _event, _window, cx| action(this, cx)))
            .into_any_element()
    }

    /// The delete confirmation, drawn over the settings dialog.
    pub(crate) fn render_task_delete(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .bg(rgba(0x0F1115CC))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .debug_selector(|| String::from("task-delete-dialog"))
                    .w(px(460.0))
                    .p(px(18.0))
                    .rounded(px(12.0))
                    .bg(rgb(theme::page()))
                    .border_1()
                    .border_color(rgb(theme::border_strong()))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(txt(tr(lang, "task.deleteTitle"), 15.0, theme::text()))
                    .child(txt(
                        tr(lang, "task.deleteDescription"),
                        12.5,
                        theme::muted(),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap(px(8.0))
                            .child(self.delete_button(
                                "task-delete-cancel",
                                tr(lang, "task.deleteCancel"),
                                false,
                                cx,
                            ))
                            .child(self.delete_button(
                                "task-delete-confirm",
                                tr(lang, "task.deleteConfirm"),
                                true,
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    /// The provider delete confirmation, drawn as a dialog over the settings
    /// panel the way the reference draws its own delete modal. The card it
    /// guards stays where it is; only the dialog is new.
    pub(crate) fn render_provider_delete(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let name = self.state.removing_provider.clone().unwrap_or_default();
        let has_credential =
            self.state
                .draft()
                .global
                .providers
                .get(&name)
                .is_some_and(|provider| {
                    provider.api_key_vault.is_some()
                        || self
                            .state
                            .vault
                            .contains(&crate::vault::provider_key(&name))
                });
        // The reference picks the description by whether a credential is
        // configured, and labels the confirm with the provider's own name.
        let title = crate::i18n::tr_with(lang, "settings.deleteTitle", &name);
        let description = if has_credential {
            crate::i18n::tr_with(lang, "settings.deleteDescriptionWithCredential", &name)
        } else {
            crate::i18n::tr_with(lang, "settings.deleteDescription", &name)
        };
        let confirm_label = crate::i18n::tr_with(lang, "settings.deleteConfirm", &name);
        let confirmed = name.clone();
        let confirm = div()
            .id("provider-delete-confirm")
            .debug_selector(|| String::from("provider-delete-confirm"))
            .px(px(16.0))
            .h(px(30.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .border_1()
            .border_color(rgb(theme::accent()))
            .bg(rgb(theme::accent()))
            .hover(|s| s.opacity(0.9))
            .child(txt(confirm_label, 13.0, theme::page()))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.state.remove_provider(&confirmed);
                cx.notify();
            }));
        let cancel = div()
            .id("provider-delete-cancel")
            .debug_selector(|| String::from("provider-delete-cancel"))
            .px(px(16.0))
            .h(px(30.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .border_1()
            .border_color(rgb(theme::border()))
            .hover(|s| s.bg(rgb(theme::hover())))
            .child(txt(tr(lang, "settings.cancel"), 13.0, theme::text()))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.state.cancel_provider_remove();
                cx.notify();
            }));
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .bg(rgba(0x0F1115CC))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .debug_selector(|| String::from("provider-delete-dialog"))
                    .w(px(460.0))
                    .p(px(18.0))
                    .rounded(px(12.0))
                    .bg(rgb(theme::page()))
                    .border_1()
                    .border_color(rgb(theme::border_strong()))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(txt(title, 15.0, theme::text()))
                    .child(txt(description, 12.5, theme::muted()))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap(px(8.0))
                            .child(cancel)
                            .child(confirm),
                    ),
            )
            .into_any_element()
    }

    /// The trust confirmation, drawn over the settings dialog.
    pub(crate) fn render_trust_confirm(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let Some(confirm) = self.trust_confirm.as_ref() else {
            return div().into_any_element();
        };
        let title = tr(lang, "settings.pluginsTrustTitle");
        let description = tr_args(
            lang,
            "settings.pluginsTrustDescription",
            &[
                ("name", confirm.title.clone()),
                ("source", confirm.source.clone()),
            ],
        );
        let mut body = div().flex().flex_col().gap(px(6.0)).child(
            txt(
                tr(lang, "settings.pluginsTrustCommands"),
                11.0,
                theme::faint(),
            )
            .font_weight(FontWeight::MEDIUM),
        );
        for (index, launch) in confirm.launches.iter().enumerate() {
            let mut block = div()
                .id(SharedString::from(format!("trust-confirm-command-{index}")))
                .debug_selector(move || format!("trust-confirm-command-{index}"))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(rgb(theme::new_session_fill()))
                .child(txt(launch.command.clone(), 12.0, theme::text()).line_height(px(16.0)));
            if let Some(cwd) = &launch.cwd {
                block = block.child(
                    txt(
                        tr_args(lang, "settings.pluginsTrustCwd", &[("path", cwd.clone())]),
                        11.0,
                        theme::faint(),
                    )
                    .line_height(px(15.0)),
                );
            }
            if !launch.env_keys.is_empty() {
                block = block.child(
                    txt(
                        tr_args(
                            lang,
                            "settings.pluginsTrustEnv",
                            &[("keys", launch.env_keys.join(", "))],
                        ),
                        11.0,
                        theme::faint(),
                    )
                    .line_height(px(15.0)),
                );
            }
            body = body.child(block);
        }
        if let Some(error) = &self.trust_error {
            body = body.child(txt(error.clone(), 11.0, theme::error()));
        }
        body = body.child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(
                    div()
                        .id("trust-confirm-cancel")
                        .debug_selector(|| String::from("trust-confirm-cancel"))
                        .px(px(16.0))
                        .h(px(30.0))
                        .rounded(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .border_1()
                        .border_color(rgb(theme::border()))
                        .hover(|s| s.bg(rgb(theme::hover())))
                        .child(txt(
                            tr(lang, "settings.pluginsTrustCancel"),
                            13.0,
                            theme::text(),
                        ))
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.cancel_trust_extension(cx);
                        })),
                )
                .child(
                    div()
                        .id("trust-confirm-apply")
                        .debug_selector(|| String::from("trust-confirm-apply"))
                        .px(px(16.0))
                        .h(px(30.0))
                        .rounded(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .border_1()
                        .border_color(rgb(theme::accent()))
                        .bg(rgb(theme::accent()))
                        .hover(|s| s.opacity(0.9))
                        .child(txt(
                            tr(lang, "settings.pluginsTrustConfirm"),
                            13.0,
                            theme::page(),
                        ))
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.confirm_trust_extension(cx);
                        })),
                ),
        );
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .bg(rgba(0x0F1115CC))
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .debug_selector(|| String::from("trust-confirm-dialog"))
                    .occlude()
                    .w(px(520.0))
                    .p(px(18.0))
                    .rounded(px(12.0))
                    .bg(rgb(theme::page()))
                    .border_1()
                    .border_color(rgb(theme::border_strong()))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(txt(title, 15.0, theme::text()))
                    .child(txt(description, 12.5, theme::muted()))
                    .child(body),
            )
            .into_any_element()
    }

    /// One button of the confirmation, carrying its own click.
    fn delete_button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        primary: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .px(px(16.0))
            .h(px(30.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .border_1()
            .border_color(rgb(if primary {
                theme::accent()
            } else {
                theme::border()
            }))
            .bg(rgb(if primary {
                theme::accent()
            } else {
                theme::page()
            }))
            .hover(|s| {
                s.bg(rgb(if primary {
                    theme::accent()
                } else {
                    theme::hover()
                }))
            })
            .child(txt(
                label,
                13.0,
                if primary {
                    theme::page()
                } else {
                    theme::text()
                },
            ))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                if primary {
                    this.task_confirm_delete(cx);
                } else {
                    this.task_cancel_delete(cx);
                }
            }))
            .into_any_element()
    }
    /// The Extensions pane, in the reference's own shape.
    fn section_builtin_plugins(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        // The tab strip is drawn by render_settings above the scroller, so it
        // stays pinned while the active tab's body scrolls.
        let mut rows: Vec<AnyElement> = Vec::new();
        if self.plugins_tab == 1 {
            rows.extend(self.mcp_rows(cx));
            return ("settings.pluginsPageTitle", "settings.mcpIntro", rows);
        }
        if self.plugins_tab == 2 {
            rows.extend(self.skills_rows(cx));
            return ("settings.pluginsPageTitle", "settings.skillsIntro", rows);
        }
        if self.plugins_tab == 3 {
            rows.extend(self.market_rows(cx));
            return ("settings.pluginsPageTitle", "settings.marketIntro", rows);
        }
        rows.push(
            self.plugins_search_box(&self.plugin_search)
                .mb(px(16.0))
                .into_any_element(),
        );

        let builtin = self.builtin_setting_rows(cx);
        if !builtin.is_empty() {
            rows.push(self.plugins_section_header(
                "builtin-settings-header",
                "settings.pluginsBuiltinSettings",
            ));
            rows.extend(builtin);
            rows.push(div().mb(px(18.0)).into_any_element());
        }

        rows.push(self.plugins_section_header(
            "experimental-plugins-header",
            "settings.pluginsExperimental",
        ));
        rows.push(self.experimental_setting_row(cx));
        rows.push(div().mb(px(18.0)).into_any_element());

        let query = self.state.plugin_query.clone();
        let all = self.installed_plugins();
        let inventory_nonempty = !all.is_empty();
        let listed: Vec<crate::installed::InstalledPlugin> = all
            .into_iter()
            .filter(|plugin| {
                query.trim().is_empty()
                    || crate::state::matches(&query, &plugin.id)
                    || crate::state::matches(&query, &plugin.name)
                    || crate::state::matches(&query, &plugin.display_name)
                    || crate::state::matches(&query, &plugin.description)
            })
            .collect();
        if inventory_nonempty && listed.is_empty() {
            rows.push(
                txt(tr(lang, "settings.noMatchingPlugins"), 12.0, theme::faint())
                    .pb(px(10.0))
                    .into_any_element(),
            );
        } else {
            rows.push(
                self.plugins_section_header(
                    "installed-plugins-header",
                    "settings.pluginsInstalled",
                ),
            );
            if listed.is_empty() {
                rows.push(self.installed_empty_state(cx));
            } else {
                for plugin in listed {
                    rows.push(self.installed_plugin_row(plugin, cx));
                }
            }
        }

        (
            "settings.pluginsPageTitle",
            "settings.pluginsPageHint",
            rows,
        )
    }

    /// The page header's two controls: Refresh and the filled Add plugin.
    fn plugins_page_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let extension_section = section_index("extensions");
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .id("plugins-panels")
                    .debug_selector(|| "plugins-panels".to_string())
                    .h(px(32.0))
                    .px(px(10.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(10.0))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .child(icon(IconName::PanelRight, 13.0, theme::muted()))
                    .child(txt(tr(lang, "settings.extensions"), 12.0, theme::text()))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if let Some(section) = extension_section {
                            this.state.settings_section = section;
                            cx.notify();
                        }
                    })),
            )
            .child(
                div()
                    .id("plugins-refresh")
                    .debug_selector(|| "plugins-refresh".to_string())
                    .h(px(32.0))
                    .px(px(10.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(10.0))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .child(icon(IconName::RefreshCw, 13.0, theme::muted()))
                    .child(txt(
                        tr(lang, "settings.pluginsRefresh"),
                        12.0,
                        theme::text(),
                    ))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.refresh_installed(cx);
                    })),
            )
            .child(
                div()
                    .id("plugins-add")
                    .debug_selector(|| "plugins-add".to_string())
                    .h(px(32.0))
                    .px(px(14.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(999.0))
                    .bg(rgb(theme::accent()))
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.9))
                    .child(icon(IconName::Plus, 12.0, theme::page()))
                    .child(txt(tr(lang, "settings.pluginsAdd"), 12.0, theme::page()))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.open_market_tab(cx);
                    })),
            )
            .into_any_element()
    }

    /// The full-width search field every Extensions tab opens with.
    fn search_box(&self, field: impl IntoElement) -> Div {
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .h(px(34.0))
            .px(px(10.0))
            .rounded(px(10.0))
            .bg(rgb(theme::new_session_fill()))
            .child(icon(IconName::Search, 14.0, theme::faint()))
            .child(field)
    }

    fn plugins_search_box(&self, input: &Entity<InputState>) -> Div {
        self.search_box(Input::new(input).appearance(false))
    }

    /// The Market tab's filter: the shared search box, with its clear control
    /// drawn only while the field holds text.
    fn extension_market_search_field(&self, cx: &mut Context<Self>) -> Div {
        let typed = !self
            .extension_market_search
            .read(cx)
            .value()
            .trim()
            .is_empty();
        self.search_box(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_1()
                .min_w_0()
                .child(Input::new(&self.extension_market_search).appearance(false))
                .when(typed, |field| field.child(self.extension_market_clear(cx))),
        )
    }

    /// The market filter's clear control.
    fn extension_market_clear(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id("extension-market-clear")
            .debug_selector(|| "extension-market-clear".to_string())
            .flex()
            .items_center()
            .justify_center()
            .w(px(18.0))
            .h(px(18.0))
            .rounded(px(4.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(icon(IconName::Close, 12.0, theme::faint()))
            .on_click(cx.listener(|this, _event, window, cx| {
                this.extension_market_search
                    .clone()
                    .update(cx, |state, cx| {
                        state.clean(window, cx);
                        state.focus(window, cx);
                    });
                cx.notify();
            }))
    }

    /// A section heading: 14px semibold in the tertiary colour, no rule.
    fn plugins_section_header(&self, id: &'static str, title: &'static str) -> AnyElement {
        div()
            .id(SharedString::from(id))
            .debug_selector(move || id.to_string())
            .h(px(20.0))
            .mb(px(6.0))
            .flex()
            .items_center()
            .child(
                txt(tr(self.state.lang, title), 14.0, theme::faint())
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .into_any_element()
    }

    /// The reference's 24px tinted rounded square, holding an initial or an icon.
    fn plugin_icon(
        &self,
        glyph: Option<IconName>,
        initial: Option<String>,
        color: u32,
    ) -> AnyElement {
        let tint = (color << 8) | 0x1A;
        let mark = match initial {
            Some(initial) => txt(initial, 12.0, color).font_weight(FontWeight::SEMIBOLD),
            None => icon(glyph.unwrap_or(IconName::Puzzle), 14.0, color),
        };
        div()
            .w(px(24.0))
            .h(px(24.0))
            .flex_none()
            .rounded(px(7.0))
            .bg(rgba(tint))
            .flex()
            .items_center()
            .justify_center()
            .child(mark)
            .into_any_element()
    }

    /// One 56px list row: icon, a title (with an optional pill), a one-line
    /// description, an optional muted metadata suffix, and a trailing control.
    fn plugin_list_row(&self, row: PluginListRow) -> Stateful<Div> {
        let PluginListRow {
            selector,
            icon,
            title,
            title_pill,
            description,
            meta,
            meta_ink,
            trailing,
        } = row;
        let debug = selector.clone();
        let title_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .child(
                txt(title, 14.0, theme::text())
                    .font_weight(FontWeight::MEDIUM)
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .whitespace_nowrap(),
            )
            .children(title_pill);
        let mut description_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .child(
                txt(description, 12.0, theme::faint())
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .whitespace_nowrap(),
            );
        if !meta.is_empty() {
            description_row = description_row.child(
                txt(meta, 11.0, meta_ink)
                    .flex_none()
                    .text_ellipsis()
                    .whitespace_nowrap(),
            );
        }
        div()
            .id(SharedString::from(selector))
            .debug_selector(move || debug.clone())
            .h(px(56.0))
            .px(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .rounded(px(8.0))
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(icon)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.0))
                    .child(title_row)
                    .child(description_row),
            )
            .child(trailing)
    }

    /// A small soft pill: the Problem and Experimental markers.
    fn plugin_pill(
        &self,
        selector: String,
        label: String,
        color: u32,
        tooltip: Option<String>,
    ) -> AnyElement {
        let debug = selector.clone();
        let tint = (color << 8) | 0x1A;
        let mut pill = div()
            .id(SharedString::from(selector))
            .debug_selector(move || debug.clone())
            .h(px(18.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .rounded(px(5.0))
            .bg(rgba(tint))
            .child(txt(label, 10.0, color));
        if let Some(tip) = tooltip {
            pill = pill.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx));
        }
        pill.into_any_element()
    }

    /// The built-in settings rows, mapped onto the panes that actually exist.
    fn builtin_setting_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let lang = self.state.lang;
        let mut rows = Vec::new();
        for (id, title, description, pane, glyph, color) in [
            (
                "web-search",
                "settings.webToolsTitle",
                "settings.webToolsDescription",
                "web-search",
                IconName::Globe,
                theme::accent(),
            ),
            (
                "tools",
                "settings.tools",
                "settings.toolsHint",
                "tools",
                IconName::ListChecks,
                theme::accent(),
            ),
            (
                "agent-loop",
                "settings.agent-loop",
                "settings.agentLoopHint",
                "agent-loop",
                IconName::RefreshCw,
                theme::warn(),
            ),
            (
                "shell",
                "settings.shell",
                "settings.shellHint",
                "shell",
                IconName::SquareTerminal,
                theme::success(),
            ),
            (
                "policy",
                "settings.policy",
                "settings.policyHint",
                "policy",
                IconName::Lock,
                theme::accent(),
            ),
        ] {
            let Some(section) = section_index(pane) else {
                continue;
            };
            let row = self
                .plugin_list_row(PluginListRow {
                    selector: format!("builtin-setting-{id}"),
                    icon: self.plugin_icon(Some(glyph), None, color),
                    title: tr(lang, title),
                    title_pill: None,
                    description: tr(lang, description),
                    meta: String::new(),
                    meta_ink: theme::faint(),
                    trailing: div().into_any_element(),
                })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    // The same write the rail's own cells make, so the row and
                    // the sidebar cannot disagree about where a pane lives.
                    this.state.settings_section = section;
                    cx.notify();
                }))
                .mb(px(8.0));
            rows.push(row.into_any_element());
        }
        rows
    }

    /// The one real experimental toggle this deployment carries.
    fn experimental_setting_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let on = self.state.draft().global.general.developer_tools;
        let pill = self.plugin_pill(
            "experimental-developer-tools-pill".to_string(),
            tr(lang, "settings.pluginsExperimentalPill"),
            theme::accent(),
            None,
        );
        let toggle = self.switch(
            "experimental-developer-tools",
            on,
            true,
            developer_tools_action,
            cx,
        );
        self.plugin_list_row(PluginListRow {
            selector: "experimental-developer-tools-row".to_string(),
            icon: self.plugin_icon(Some(IconName::Beaker), None, theme::warn()),
            title: tr(lang, "settings.pluginsDeveloperTools"),
            title_pill: Some(pill),
            description: tr(lang, "settings.developerToolsDescription"),
            meta: String::new(),
            meta_ink: theme::faint(),
            trailing: toggle,
        })
        .mb(px(8.0))
        .into_any_element()
    }

    /// One installed row: tinted initial, the display title with the optional
    /// Problem pill, the manifest description and the muted version/source
    /// suffix, then the toggle at the far right.
    fn installed_plugin_row(
        &self,
        plugin: crate::installed::InstalledPlugin,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let id = plugin.id.clone();
        let color = match plugin.standard {
            crate::settings::global::InstalledStandard::Codex => theme::warn(),
            crate::settings::global::InstalledStandard::Dsh => theme::accent(),
            crate::settings::global::InstalledStandard::Local => theme::success(),
        };
        let mut pills: Vec<AnyElement> = Vec::new();
        if plugin.problem() {
            let kinds = plugin.refused_kinds();
            let tip = if kinds.is_empty() {
                // A package that could not be read is a problem too, but not a
                // refusal, so it must not borrow the refusal sentence.
                tr(lang, "settings.pluginsLoadErrorTooltip")
            } else {
                tr_args(lang, "settings.pluginsProblemTooltip", &[("kinds", kinds)])
            };
            pills.push(self.plugin_pill(
                format!("installed-problem-{id}"),
                tr(lang, plugin.problem_label_key()),
                theme::warn(),
                Some(tip),
            ));
        }
        if plugin.needs_trust() {
            pills.push(self.plugin_pill(
                format!("installed-needs-trust-{id}"),
                tr(lang, "settings.pluginsNeedsTrust"),
                theme::warn(),
                Some(tr(lang, "settings.pluginsNeedsTrustTooltip")),
            ));
        }
        let pill = (!pills.is_empty()).then(|| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .children(pills)
                .into_any_element()
        });
        let mut meta_parts = Vec::new();
        if !plugin.version.is_empty() {
            meta_parts.push(format!("v{}", plugin.version));
        }
        if !plugin.name.is_empty() && plugin.name != plugin.title() {
            meta_parts.push(plugin.name.clone());
        }
        if !plugin.source_label.is_empty() {
            meta_parts.push(plugin.source_label.clone());
        }
        let meta = meta_parts.join(" · ");
        let toggle_id = id.clone();
        let toggle = self.switch(
            format!("installed-toggle-{id}"),
            plugin.enabled,
            true,
            move |shell, _on, cx| shell.toggle_installed_extension(&toggle_id, cx),
            cx,
        );
        let key = id.clone();
        let open = self.installed_open.contains(&id);
        let row = self
            .plugin_list_row(PluginListRow {
                selector: format!("installed-row-{id}"),
                icon: self.plugin_icon(None, Some(plugin.initial()), color),
                title: plugin.title().to_string(),
                title_pill: pill,
                description: plugin.description.clone(),
                meta,
                meta_ink: theme::faint(),
                trailing: toggle,
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _event, _window, cx| {
                if !this.installed_open.remove(&key) {
                    this.installed_open.insert(key.clone());
                }
                cx.notify();
            }));
        let mut block = div().flex().flex_col().mb(px(8.0)).child(row);
        if open {
            block = block.child(self.installed_plugin_detail(&plugin, cx));
        }
        block.into_any_element()
    }

    /// The disclosure under an installed row: what the package is, where it
    /// came from, what it can do, which parts were refused, and - for an
    /// untrusted package that declares MCP servers - the exact commands it
    /// would run and the control that asks for approval.
    fn installed_plugin_detail(
        &self,
        plugin: &crate::installed::InstalledPlugin,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let mut lines = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(rgb(theme::new_session_fill()));
        if !plugin.mcp_launches.is_empty() {
            lines = lines.child(self.installed_trust_section(plugin, cx));
        }
        lines = lines
            .child(self.settings_detail_line(
                "settings.pluginsDetailStandard",
                plugin.standard.label().to_string(),
            ))
            .child(self.settings_detail_line(
                "settings.pluginsDetailVersion",
                if plugin.version.is_empty() {
                    "—".to_string()
                } else {
                    plugin.version.clone()
                },
            ))
            .child(self.settings_detail_line(
                "settings.pluginsDetailSource",
                if plugin.source_label.is_empty() {
                    "—".to_string()
                } else {
                    plugin.source_label.clone()
                },
            ))
            .child(self.settings_detail_line(
                "settings.pluginsDetailInstallTarget",
                if plugin.install_target.is_empty() {
                    "—".to_string()
                } else {
                    plugin.install_target.clone()
                },
            ))
            .child(
                self.settings_detail_line(
                    "settings.pluginsDetailPath",
                    plugin
                        .path
                        .clone()
                        .unwrap_or_else(|| tr(lang, "settings.pluginsNoPath")),
                ),
            )
            .child(self.settings_detail_line(
                "settings.pluginsDetailCapabilities",
                if plugin.capabilities.is_empty() {
                    tr(lang, "settings.pluginsNoCapabilities")
                } else {
                    plugin.capability_line()
                },
            ));
        if let Some(error) = &plugin.load_error {
            lines = lines.child(
                txt(tr(lang, "settings.pluginsProblem"), 11.0, theme::faint())
                    .font_weight(FontWeight::MEDIUM),
            );
            lines = lines.child(
                div()
                    .debug_selector(|| format!("installed-load-error-{}", plugin.id))
                    .child(txt(error.clone(), 11.0, theme::error()).line_height(px(15.0))),
            );
        }
        if !plugin.refusals.is_empty() {
            lines = lines.child(
                txt(
                    tr(lang, "settings.pluginsUnsupportedParts"),
                    11.0,
                    theme::faint(),
                )
                .font_weight(FontWeight::MEDIUM),
            );
            lines = lines.child(
                txt(
                    tr(lang, "settings.pluginsPartialHint"),
                    11.0,
                    theme::faint(),
                )
                .line_height(px(15.0)),
            );
        }
        for (index, refusal) in plugin.refusals.iter().enumerate() {
            lines = lines.child(
                div()
                    .id(SharedString::from(format!(
                        "installed-refusal-{}-{index}",
                        plugin.id
                    )))
                    .debug_selector({
                        let id = plugin.id.clone();
                        move || format!("installed-refusal-{id}-{index}")
                    })
                    .child(
                        txt(
                            format!("{}: {}", refusal.feature, refusal.reason),
                            11.0,
                            theme::faint(),
                        )
                        .line_height(px(15.0)),
                    ),
            );
        }
        div()
            .id(SharedString::from(format!(
                "installed-detail-{}",
                plugin.id
            )))
            .debug_selector({
                let id = plugin.id.clone();
                move || format!("installed-detail-{id}")
            })
            .mb(px(8.0))
            .child(lines)
            .into_any_element()
    }

    /// The MCP declaration of one package, with the approval control when the
    /// package is not trusted yet.
    fn installed_trust_section(
        &self,
        plugin: &crate::installed::InstalledPlugin,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let mut section = div().flex().flex_col().gap(px(4.0)).child(
            txt(
                tr(lang, "settings.pluginsTrustCommands"),
                11.0,
                theme::faint(),
            )
            .font_weight(FontWeight::MEDIUM),
        );
        for (index, launch) in plugin.mcp_launches.iter().enumerate() {
            let id = plugin.id.clone();
            let mut row = div()
                .id(SharedString::from(format!("installed-mcp-{id}-{index}")))
                .debug_selector(move || format!("installed-mcp-{id}-{index}"))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(txt(launch.command.clone(), 11.0, theme::text()).line_height(px(15.0)));
            if let Some(cwd) = &launch.cwd {
                row = row.child(
                    txt(
                        tr_args(lang, "settings.pluginsTrustCwd", &[("path", cwd.clone())]),
                        11.0,
                        theme::faint(),
                    )
                    .line_height(px(15.0)),
                );
            }
            if !launch.env_keys.is_empty() {
                row = row.child(
                    txt(
                        tr_args(
                            lang,
                            "settings.pluginsTrustEnv",
                            &[("keys", launch.env_keys.join(", "))],
                        ),
                        11.0,
                        theme::faint(),
                    )
                    .line_height(px(15.0)),
                );
            }
            section = section.child(row);
        }
        if plugin.needs_trust() {
            let confirm = TrustConfirm {
                id: plugin.id.clone(),
                title: plugin.title().to_string(),
                source: if plugin.source_label.is_empty() {
                    "—".to_string()
                } else {
                    plugin.source_label.clone()
                },
                launches: plugin.mcp_launches.clone(),
            };
            section = section.child(
                div()
                    .id(SharedString::from(format!("installed-trust-{}", plugin.id)))
                    .debug_selector({
                        let id = plugin.id.clone();
                        move || format!("installed-trust-{id}")
                    })
                    .mt(px(4.0))
                    .h(px(26.0))
                    .px(px(12.0))
                    .rounded(px(7.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .bg(rgb(theme::warn()))
                    .hover(|s| s.opacity(0.9))
                    .child(txt(
                        tr(lang, "settings.pluginsTrustEnable"),
                        11.0,
                        theme::page(),
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.begin_trust_extension(confirm.clone());
                        cx.notify();
                    })),
            );
        }
        section.into_any_element()
    }

    /// One label/value line in the installed disclosure.
    fn settings_detail_line(&self, label: &'static str, value: String) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(6.0))
            .child(
                txt(tr(self.state.lang, label), 11.0, theme::faint())
                    .w(px(96.0))
                    .flex_none(),
            )
            .child(
                txt(value, 11.0, theme::muted())
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .whitespace_nowrap(),
            )
            .into_any_element()
    }

    /// The installed section's empty state: one sentence and the action that
    /// opens the market tab, so the region is never a blank.
    fn installed_empty_state(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        div()
            .id("installed-empty")
            .debug_selector(|| "installed-empty".to_string())
            .py(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(txt(
                tr(lang, "settings.pluginsInstalledEmpty"),
                12.0,
                theme::faint(),
            ))
            .child(
                div()
                    .id("installed-empty-market")
                    .debug_selector(|| "installed-empty-market".to_string())
                    .h(px(22.0))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .child(txt(
                        tr(lang, "settings.pluginsBrowseMarket"),
                        12.0,
                        theme::accent(),
                    ))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.open_market_tab(cx);
                    })),
            )
            .into_any_element()
    }

    /// The installed inventory joined with package metadata, in file order.
    pub(crate) fn installed_plugins(&mut self) -> Vec<crate::installed::InstalledPlugin> {
        let records = self.state.draft().global.extensions.clone();
        let mut plugins = Vec::with_capacity(records.len());
        for record in &records {
            let enabled = self.plugin_enabled(&record.id);
            plugins.push(self.installed_cache.resolve(record, enabled));
        }
        plugins
    }

    /// Switch one installed package on or off and persist immediately.
    pub(crate) fn toggle_installed_extension(&mut self, id: &str, cx: &mut Context<Self>) {
        self.state.toggle_plugin_off(id);
        self.persist_market_change(cx);
    }

    /// Open the confirmation that approves one installed package's commands.
    pub(crate) fn begin_trust_extension(&mut self, confirm: TrustConfirm) {
        self.trust_confirm = Some(confirm);
        self.trust_error = None;
    }

    /// Dismiss the confirmation without approving anything.
    pub(crate) fn cancel_trust_extension(&mut self, cx: &mut Context<Self>) {
        if let Some(confirm) = self.trust_confirm.take() {
            self.state.decline_trust(&confirm.id);
        }
        self.trust_error = None;
        cx.notify();
    }

    /// Approve the package the dialog names: trust it, enable it and persist.
    pub(crate) fn confirm_trust_extension(&mut self, cx: &mut Context<Self>) {
        let Some(confirm) = self.trust_confirm.clone() else {
            return;
        };
        if self.state.trust_extension(&confirm.id) {
            self.installed_cache.clear();
            self.trust_confirm = None;
            self.trust_error = None;
        } else {
            // The store refused or the write failed. The dialog stays open so
            // the refusal is visible where the decision was made.
            self.trust_error = Some(tr(self.state.lang, "settings.pluginsTrustFailed"));
        }
        cx.notify();
    }

    /// Re-read the installed packages, and the market too once it has loaded.
    pub(crate) fn refresh_installed(&mut self, cx: &mut Context<Self>) {
        self.installed_cache.clear();
        if self.market_loaded {
            self.refresh_market(cx);
        } else {
            cx.notify();
        }
    }

    /// Leave the plugin list for the market tab that installs plugins.
    pub(crate) fn open_market_tab(&mut self, cx: &mut Context<Self>) {
        self.plugins_tab = 3;
        if self.market_loaded {
            cx.notify();
        } else {
            self.refresh_market(cx);
        }
    }

    /// Reload the local packages and every configured remote index.
    pub(crate) fn refresh_market(&mut self, cx: &mut Context<Self>) {
        // A second press while a catalog is in flight would duplicate the
        // same request; the in-flight chip already says work is happening.
        if self.market_fetching > 0 {
            return;
        }
        let scan = crate::market::discover();
        self.market = scan.plugins;
        self.market_error = (!scan.errors.is_empty()).then(|| scan.errors.join("; "));
        self.market_loaded = true;
        self.market_limit = 60;
        self.market_fetch_error = None;
        self.market_install_error = None;
        self.fetch_builtin_providers(cx);
        let urls = self.state.draft().global.market_indexes.clone();
        self.fetch_market_indexes(urls, cx);
    }

    /// Fetch the two catalogs BSH ships with.
    fn fetch_builtin_providers(&mut self, cx: &mut Context<Self>) {
        for provider in crate::market::BUILTIN_PROVIDERS {
            let provider = *provider;
            self.market_fetching += 1;
            let (tx, rx) = async_channel::bounded(1);
            self.state.runner.rt().spawn(async move {
                let result = crate::market::fetch_builtin(&provider).await;
                let _ = tx.send((provider, result)).await;
            });
            cx.spawn(async move |this, cx| {
                let outcome = rx.recv().await;
                let _ = this.update(cx, |this, cx| {
                    this.market_fetching = this.market_fetching.saturating_sub(1);
                    match outcome {
                        Ok((provider, Ok(rows))) => {
                            let url = provider.display_url.to_string();
                            this.market.retain(|plugin| match &plugin.origin {
                                crate::market::MarketOrigin::Remote { index_url, .. } => {
                                    index_url != &url
                                }
                                crate::market::MarketOrigin::Local => true,
                            });
                            this.market.extend(rows);
                            crate::market::sort_market(&mut this.market);
                            this.market_fetch_error = None;
                        }
                        Ok((provider, Err(error))) => {
                            this.market_fetch_error = Some(format!("{}: {error}", provider.title));
                        }
                        Err(_) => {
                            this.market_fetch_error =
                                Some("the market fetch channel closed".to_string());
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Fetch every URL, merging each index into the market when it answers.
    fn fetch_market_indexes(&mut self, urls: Vec<String>, cx: &mut Context<Self>) {
        if urls.is_empty() {
            // The built-in fetches may still be in flight; their own count
            // decides when the spinner goes away.
            return;
        }
        self.market_fetching += urls.len();
        for url in urls {
            let requested = url.clone();
            let (tx, rx) = async_channel::bounded(1);
            self.state.runner.rt().spawn(async move {
                let result = crate::market::fetch_index(&url).await;
                let _ = tx.send(result).await;
            });
            cx.spawn(async move |this, cx| {
                let outcome = rx.recv().await;
                let _ = this.update(cx, |this, cx| {
                    this.market_fetching = this.market_fetching.saturating_sub(1);
                    // A source removed while its fetch was in flight must not
                    // put its rows back.
                    if !this
                        .state
                        .draft()
                        .global
                        .market_indexes
                        .iter()
                        .any(|configured| configured == &requested)
                    {
                        cx.notify();
                        return;
                    }
                    match outcome {
                        Ok(Ok(index)) => {
                            let remote_url = index.url.clone();
                            this.market.retain(|plugin| match &plugin.origin {
                                crate::market::MarketOrigin::Remote { index_url, .. } => {
                                    index_url != &remote_url
                                }
                                crate::market::MarketOrigin::Local => true,
                            });
                            this.market
                                .extend(crate::market::remote_market_plugins(&index));
                            crate::market::sort_market(&mut this.market);
                            this.market_fetch_error = None;
                        }
                        Ok(Err(error)) => this.market_fetch_error = Some(error),
                        Err(_) => {
                            this.market_fetch_error =
                                Some("the market fetch channel closed".to_string());
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Add the URL in the source field to the draft and fetch it.
    pub(crate) fn add_market_source(&mut self, cx: &mut Context<Self>) {
        let raw = self.market_url.read(cx).value().to_string();
        match self.state.add_market_index(&raw) {
            Ok(url) => {
                self.market_fetch_error = None;
                self.fetch_market_indexes(vec![url], cx);
            }
            Err(error) => {
                self.market_fetch_error = Some(error);
                cx.notify();
            }
        }
    }

    /// Remove one configured index and the rows it contributed.
    pub(crate) fn remove_market_source(&mut self, url: &str, cx: &mut Context<Self>) {
        self.state.remove_market_index(url);
        self.market.retain(|plugin| match &plugin.origin {
            crate::market::MarketOrigin::Remote { index_url, .. } => index_url != url,
            crate::market::MarketOrigin::Local => true,
        });
        cx.notify();
    }

    /// Persist the extension inventory and disabled list after a market
    /// action, without closing the dialog or committing unrelated draft edits.
    fn persist_market_change(&mut self, cx: &mut Context<Self>) {
        // Install, uninstall and enable all change the record or its
        // directory, so the next list re-reads the packages it draws.
        self.installed_cache.clear();
        match self.state.persist_extension_state() {
            Ok(()) => {}
            Err(error) => {
                self.market_install_error = Some(format!("saving extension state: {error}"));
            }
        }
        cx.notify();
    }

    /// Download and register one remote plugin.
    pub(crate) fn install_remote_market(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(plugin) = self.market.get(index).cloned() else {
            return;
        };
        let id = plugin.id.clone();
        let install = plugin.install.clone();
        // The record the completion writes carries the metadata the row already
        // read; the package directory stays the authoritative load source.
        let record = plugin.clone();
        let install_target = match &install {
            crate::market::MarketInstall::Remote { spec, .. } => spec.clone(),
            crate::market::MarketInstall::GitHub { repository, path } => {
                format!("{repository}#{path}")
            }
            crate::market::MarketInstall::Local(path) => path.display().to_string(),
        };
        self.market_installing = Some(id.clone());
        self.market_install_error = None;
        let root = crate::settings::dir().join("extensions");
        let result_id = id.clone();
        let (tx, rx) = async_channel::bounded(1);
        match install {
            crate::market::MarketInstall::Remote { spec, registry } => {
                let install_id = id.clone();
                self.state.runner.rt().spawn(async move {
                    let installed = tokio::task::spawn_blocking(move || {
                        crate::market::install_remote(
                            &root,
                            &install_id,
                            &spec,
                            registry.as_deref(),
                        )
                    })
                    .await;
                    let _ = tx.send((result_id, installed)).await;
                });
            }
            crate::market::MarketInstall::GitHub { repository, path } => {
                let install_id = id.clone();
                self.state.runner.rt().spawn(async move {
                    let installed = tokio::task::spawn_blocking(move || {
                        crate::market::install_github(&root, &install_id, &repository, &path)
                    })
                    .await;
                    let _ = tx.send((result_id, installed)).await;
                });
            }
            crate::market::MarketInstall::Local(_) => return,
        }
        cx.spawn(async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update(cx, |this, cx| {
                this.market_installing = None;
                match outcome {
                    Ok((_id, Ok(Ok(path)))) => {
                        this.state
                            .install_extension(&record, &path, true, &install_target);
                        this.market_install_error = None;
                        this.persist_market_change(cx);
                    }
                    Ok((_, Ok(Err(error)))) => this.market_install_error = Some(error),
                    Ok((_, Err(error))) => {
                        this.market_install_error = Some(format!("install task failed: {error}"));
                    }
                    Err(_) => {
                        this.market_install_error = Some("the install channel closed".to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The remote-index source editor, as a compact disclosure.
    fn market_sources(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let lang = self.state.lang;
        let sources = self.state.draft().global.market_indexes.clone();
        let builtin = crate::market::BUILTIN_PROVIDERS.len();
        let open = self.market_sources_open;
        let mut rows: Vec<AnyElement> = Vec::new();
        let summary = tr_args(
            lang,
            "settings.marketSourcesSummary",
            &[
                ("builtin", builtin.to_string()),
                ("custom", sources.len().to_string()),
            ],
        );
        rows.push(
            div()
                .id(SharedString::from("market-sources-toggle"))
                .debug_selector(|| String::from("market-sources-toggle"))
                .mb(px(6.0))
                .h(px(30.0))
                .px(px(4.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme::hover())))
                .child(icon(
                    if open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    },
                    12.0,
                    theme::muted(),
                ))
                .child(txt(tr(lang, "settings.marketSources"), 12.0, theme::text()))
                .child(txt(summary, 11.0, theme::faint()).flex_1())
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.market_sources_open = !this.market_sources_open;
                    cx.notify();
                }))
                .into_any_element(),
        );
        if !open {
            return rows;
        }
        for (index, provider) in crate::market::BUILTIN_PROVIDERS.iter().enumerate() {
            let selector = format!("market-source-builtin-{index}");
            rows.push(
                div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector.clone())
                    .mb(px(4.0))
                    .h(px(26.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(IconName::Globe, 12.0, theme::faint()))
                    .child(
                        txt(
                            format!("{} · {}", provider.title, provider.display_url),
                            11.0,
                            theme::faint(),
                        )
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden(),
                    )
                    .child(txt(tr(lang, "settings.marketBuiltin"), 9.0, theme::muted()))
                    .into_any_element(),
            );
        }
        for (index, url) in sources.iter().enumerate() {
            let selector = format!("market-source-remove-{index}");
            let remove_url = url.clone();
            rows.push(
                div()
                    .mb(px(4.0))
                    .h(px(26.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(IconName::Globe, 12.0, theme::faint()))
                    .child(
                        txt(url.clone(), 11.0, theme::faint())
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden(),
                    )
                    .child(
                        div()
                            .id(SharedString::from(selector.clone()))
                            .debug_selector(move || selector.clone())
                            .h(px(22.0))
                            .px(px(8.0))
                            .flex()
                            .items_center()
                            .rounded(px(999.0))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(theme::hover())))
                            .child(txt(
                                tr(lang, "settings.marketRemoveSource"),
                                10.0,
                                theme::muted(),
                            ))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.remove_market_source(&remove_url, cx);
                            })),
                    )
                    .into_any_element(),
            );
        }
        if sources.is_empty() {
            rows.push(
                txt(tr(lang, "settings.marketNoSources"), 11.0, theme::faint())
                    .mb(px(6.0))
                    .into_any_element(),
            );
        }
        rows.push(
            div()
                .mb(px(8.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(34.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(10.0))
                        .rounded(px(10.0))
                        .bg(rgb(theme::new_session_fill()))
                        .child(icon(IconName::Globe, 13.0, theme::faint()))
                        .child(Input::new(&self.market_url).appearance(false)),
                )
                .child(
                    div()
                        .id(SharedString::from("market-source-add"))
                        .debug_selector(|| String::from("market-source-add"))
                        .h(px(34.0))
                        .px(px(14.0))
                        .flex()
                        .items_center()
                        .rounded(px(999.0))
                        .bg(rgb(theme::accent()))
                        .cursor_pointer()
                        .child(txt(
                            tr(lang, "settings.marketAddSource"),
                            12.0,
                            theme::page(),
                        ))
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.add_market_source(cx);
                        })),
                )
                .into_any_element(),
        );
        rows
    }

    /// The Plugin Market tab: local Codex and DSH packages plus remote indexes,
    /// with their install state.
    fn market_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let lang = self.state.lang;
        let mut rows: Vec<AnyElement> = Vec::new();
        rows.push(
            div()
                .mb(px(16.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(self.plugins_search_box(&self.market_search)),
                )
                .child(
                    div()
                        .id(SharedString::from("market-refresh"))
                        .debug_selector(|| String::from("market-refresh"))
                        .h(px(34.0))
                        .px(px(12.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .rounded(px(10.0))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme::hover())))
                        .child(icon(IconName::RefreshCw, 13.0, theme::muted()))
                        .child(txt(tr(lang, "settings.marketRefresh"), 12.0, theme::text()))
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.refresh_market(cx);
                        })),
                )
                .into_any_element(),
        );
        rows.extend(self.market_sources(cx));
        rows.push(
            txt(tr(lang, "settings.marketLocalOnly"), 11.0, theme::faint())
                .pb(px(4.0))
                .into_any_element(),
        );
        rows.push(
            txt(tr(lang, "settings.marketApplyHint"), 11.0, theme::faint())
                .pb(px(8.0))
                .into_any_element(),
        );
        let codex = self
            .market
            .iter()
            .filter(|plugin| !plugin.is_remote() && plugin.standard == ExtensionStandard::Codex)
            .count();
        let dsh = self
            .market
            .iter()
            .filter(|plugin| {
                !plugin.is_remote() && plugin.standard == ExtensionStandard::DeepSeekHarness
            })
            .count();
        let remote = self
            .market
            .iter()
            .filter(|plugin| plugin.is_remote())
            .count();
        let mut counts = div()
            .mb(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0));
        if codex > 0 {
            counts = counts.child(self.market_count_chip(
                tr_args(
                    lang,
                    "settings.marketCountCodex",
                    &[("count", codex.to_string())],
                ),
                theme::warn(),
            ));
        }
        if dsh > 0 {
            counts = counts.child(self.market_count_chip(
                tr_args(
                    lang,
                    "settings.marketCountDsh",
                    &[("count", dsh.to_string())],
                ),
                theme::accent(),
            ));
        }
        if remote > 0 {
            counts = counts.child(self.market_count_chip(
                tr_args(
                    lang,
                    "settings.marketCountRemote",
                    &[("count", remote.to_string())],
                ),
                theme::success(),
            ));
        }
        if self.market_fetching > 0 {
            counts = counts
                .child(self.market_count_chip(tr(lang, "settings.marketFetching"), theme::muted()));
        }
        rows.push(counts.into_any_element());
        if let Some(error) = &self.market_error {
            rows.push(self.market_banner(tr_args(
                lang,
                "settings.marketError",
                &[("error", error.clone())],
            )));
        }
        if let Some(error) = &self.market_fetch_error {
            rows.push(self.market_banner(tr_args(
                lang,
                "settings.marketError",
                &[("error", error.clone())],
            )));
        }
        if let Some(error) = &self.market_install_error {
            rows.push(self.market_banner(tr_args(
                lang,
                "settings.marketInstallError",
                &[("error", error.clone())],
            )));
        }
        let query = self.market_query.clone();
        let installed: std::collections::HashSet<String> = self
            .state
            .draft()
            .global
            .extensions
            .iter()
            .filter(|extension| extension.path.is_some())
            .map(|extension| extension.id.clone())
            .collect();
        let disabled: std::collections::HashSet<String> = self
            .state
            .draft()
            .workspace
            .disabled
            .extensions
            .iter()
            .cloned()
            .collect();
        let listed: Vec<usize> = self
            .market
            .iter()
            .enumerate()
            .filter(|(_, plugin)| {
                query.trim().is_empty()
                    || crate::state::matches(&query, &plugin.name)
                    || crate::state::matches(&query, &plugin.id)
                    || crate::state::matches(&query, &plugin.description)
                    || plugin
                        .keywords
                        .iter()
                        .any(|keyword| crate::state::matches(&query, keyword))
            })
            .map(|(index, _)| index)
            .collect();
        if listed.is_empty() {
            rows.push(
                div()
                    .py(px(30.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(IconName::Search, 22.0, theme::faint()))
                    .child(txt(
                        tr(
                            lang,
                            if self.market.is_empty() {
                                "settings.marketEmpty"
                            } else {
                                "settings.noMatchingPlugins"
                            },
                        ),
                        13.0,
                        theme::muted(),
                    ))
                    .child(txt(
                        tr(lang, "settings.marketEmptyHint"),
                        11.0,
                        theme::faint(),
                    ))
                    .into_any_element(),
            );
        }
        let limit = self.market_limit.min(listed.len());
        // The cap belongs ABOVE the list: a reader who sees only the first
        // screen must know a large catalog is windowed, not exhausted.
        if listed.len() > limit {
            rows.push(
                div()
                    .mb(px(8.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        txt(
                            tr_args(
                                lang,
                                "settings.marketLimited",
                                &[
                                    ("shown", limit.to_string()),
                                    ("total", listed.len().to_string()),
                                ],
                            ),
                            11.0,
                            theme::faint(),
                        )
                        .flex_1()
                        .min_w_0(),
                    )
                    .child(
                        div()
                            .id("market-show-more")
                            .debug_selector(|| String::from("market-show-more"))
                            .h(px(28.0))
                            .px(px(12.0))
                            .flex()
                            .items_center()
                            .rounded(px(999.0))
                            .bg(rgb(theme::new_session_fill()))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(theme::hover())))
                            .child(txt(
                                tr(lang, "settings.marketShowMore"),
                                11.0,
                                theme::text(),
                            ))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.market_limit = this.market_limit.saturating_add(60);
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        let shown = &listed[..limit];
        for index in shown {
            let plugin = &self.market[*index];
            rows.push(self.market_row(
                *index,
                plugin,
                installed.contains(&plugin.id),
                !disabled.contains(&plugin.id),
                cx,
            ));
        }
        rows
    }

    /// Enable or disable one INSTALLED market plugin in the draft.
    pub(crate) fn toggle_market_plugin(&mut self, id: &str, cx: &mut Context<Self>) {
        let installed = self
            .state
            .draft()
            .global
            .extensions
            .iter()
            .any(|extension| extension.id == id && extension.path.is_some());
        if !installed {
            return;
        }
        self.state.toggle_plugin_off(id);
        self.market_install_error = None;
        self.persist_market_change(cx);
    }

    /// A small summary chip in the market toolbar.
    fn market_count_chip(&self, label: String, color: u32) -> AnyElement {
        div()
            .h(px(22.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(5.0))
            .rounded(px(999.0))
            .bg(rgb(theme::new_session_fill()))
            .child(
                div()
                    .w(px(6.0))
                    .h(px(6.0))
                    .rounded(px(999.0))
                    .bg(rgb(color)),
            )
            .child(txt(label, 11.0, theme::muted()))
            .into_any_element()
    }

    /// A soft error banner shared by discovery, fetch, and install failures.
    fn market_banner(&self, message: String) -> AnyElement {
        div()
            .mb(px(8.0))
            .p(px(10.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(rgb(theme::error()))
            .bg(rgb(theme::page()))
            .flex()
            .flex_row()
            .items_start()
            .gap(px(8.0))
            .child(icon(IconName::TriangleAlert, 14.0, theme::error()))
            .child(
                txt(message, 11.0, theme::error())
                    .flex_1()
                    .min_w_0()
                    .line_height(px(16.0)),
            )
            .into_any_element()
    }

    /// One market package as a 56px list row: tinted standard mark, name,
    /// standard/install pills, description and version/source suffix, with the
    /// Install or Installed controls at the far right.
    fn market_row(
        &self,
        index: usize,
        plugin: &crate::market::MarketPlugin,
        installed: bool,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let (badge, badge_color) = match plugin.origin {
            crate::market::MarketOrigin::Remote { .. } => ("Remote", theme::success()),
            crate::market::MarketOrigin::Local => {
                if plugin.standard == ExtensionStandard::Codex {
                    ("Codex", theme::warn())
                } else {
                    ("DSH", theme::accent())
                }
            }
        };
        let initial = plugin
            .name
            .chars()
            .find(|character| character.is_alphanumeric())
            .map(|character| character.to_uppercase().to_string())
            .unwrap_or_else(|| "?".to_string());
        let mut pills = vec![self.plugin_pill(
            format!("market-badge-{index}"),
            badge.to_string(),
            badge_color,
            None,
        )];
        if installed {
            pills.push(self.plugin_pill(
                format!("market-status-installed-{index}"),
                tr(lang, "settings.marketInstalled"),
                theme::accent(),
                None,
            ));
            pills.push(self.plugin_pill(
                format!(
                    "market-status-{}-{index}",
                    if enabled { "enabled" } else { "disabled" }
                ),
                tr(
                    lang,
                    if enabled {
                        "settings.marketEnabled"
                    } else {
                        "settings.marketDisabled"
                    },
                ),
                if enabled {
                    theme::success()
                } else {
                    theme::muted()
                },
                None,
            ));
        }
        if plugin.refusals > 0 {
            pills.push(self.plugin_pill(
                format!("market-status-refused-{index}"),
                tr_args(
                    lang,
                    "settings.marketRefusedShort",
                    &[("count", plugin.refusals.to_string())],
                ),
                theme::warn(),
                None,
            ));
        }
        let pills = Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .children(pills)
                .into_any_element(),
        );
        let mut meta_parts = Vec::new();
        if !plugin.version.is_empty() {
            meta_parts.push(if plugin.version == "latest" {
                plugin.version.clone()
            } else {
                format!("v{}", plugin.version)
            });
        }
        if !plugin.source_label.is_empty() {
            meta_parts.push(plugin.source_label.clone());
        }
        if !plugin.loaded_capabilities.is_empty() {
            meta_parts.push(
                plugin
                    .loaded_capabilities
                    .iter()
                    .map(|capability| capability.as_str())
                    .collect::<Vec<_>>()
                    .join(" · "),
            );
        }
        let meta = meta_parts.join(" · ");
        let mut actions = div().flex().flex_row().items_center().gap(px(6.0));
        if installed {
            let toggle_id = plugin.id.clone();
            actions = actions.child(self.switch(
                format!("market-toggle-{index}"),
                enabled,
                true,
                move |shell, _on, cx| shell.toggle_market_plugin(&toggle_id, cx),
                cx,
            ));
            let uninstall_selector = format!("market-uninstall-{index}");
            let uninstall_id = plugin.id.clone();
            actions = actions.child(
                div()
                    .id(SharedString::from(uninstall_selector.clone()))
                    .debug_selector(move || uninstall_selector.clone())
                    .h(px(26.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .rounded(px(999.0))
                    .border_1()
                    .border_color(rgb(theme::border_soft()))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .child(txt(
                        tr(lang, "settings.marketUninstall"),
                        10.0,
                        theme::muted(),
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.state.uninstall_extension(&uninstall_id);
                        this.market_install_error = None;
                        this.persist_market_change(cx);
                    })),
            );
        } else if self.market_installing.as_deref() == Some(plugin.id.as_str()) {
            actions = actions.child(
                div()
                    .h(px(28.0))
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .rounded(px(999.0))
                    .bg(rgb(theme::new_session_fill()))
                    .child(txt(
                        tr(lang, "settings.marketInstalling"),
                        11.0,
                        theme::muted(),
                    )),
            );
        } else {
            let install_selector = format!("market-install-{index}");
            let record = plugin.clone();
            let mut button = div()
                .id(SharedString::from(install_selector.clone()))
                .debug_selector(move || install_selector.clone())
                .h(px(28.0))
                .px(px(14.0))
                .flex()
                .items_center()
                .rounded(px(999.0))
                .bg(rgb(theme::accent()))
                .cursor_pointer()
                .child(txt(tr(lang, "settings.marketInstall"), 11.0, theme::page()));
            button = match plugin.install.clone() {
                crate::market::MarketInstall::Local(source) => {
                    let target = source.display().to_string();
                    button.on_click(cx.listener(move |this, _event, _window, cx| {
                        this.state
                            .install_extension(&record, &source, false, &target);
                        this.market_install_error = None;
                        this.persist_market_change(cx);
                    }))
                }
                crate::market::MarketInstall::Remote { .. }
                | crate::market::MarketInstall::GitHub { .. } => {
                    button.on_click(cx.listener(move |this, _event, _window, cx| {
                        this.install_remote_market(index, cx);
                    }))
                }
            };
            actions = actions.child(button);
        }
        self.plugin_list_row(PluginListRow {
            selector: format!("market-card-{index}"),
            icon: self.plugin_icon(None, Some(initial), badge_color),
            title: plugin.name.clone(),
            title_pill: pills,
            description: plugin.description.clone(),
            meta,
            meta_ink: theme::faint(),
            trailing: actions.into_any_element(),
        })
        .into_any_element()
    }

    pub(crate) fn toggle_source(&mut self, name: &str, cx: &mut Context<Self>) {
        let mut sources = self.state.draft().global.skill_sources();
        for source in sources.iter_mut() {
            if source.name == name {
                source.enabled = !source.enabled;
            }
        }
        self.state.draft_mut().global.set_skill_sources(sources);
        self.write_skill_state(cx, SkillWrite::Source(name.to_string()));
    }

    /// Flip one skill's switch and write it immediately.
    pub(crate) fn toggle_skill(&mut self, name: &str, cx: &mut Context<Self>) {
        self.state.toggle_skill_off(name);
        self.write_skill_state(cx, SkillWrite::Disabled);
    }

    /// Write one skills fact and surface a refused write in the pane.
    fn write_skill_state(&mut self, cx: &mut Context<Self>, what: SkillWrite) {
        let outcome = match what {
            SkillWrite::Disabled => self.state.persist_disabled_skills(),
            SkillWrite::Source(name) => self.state.persist_skill_source_enabled(&name),
        };
        self.skills_save_error = outcome.err().map(|error| error.to_string());
        cx.notify();
    }

    /// Drop one source from the DRAFT.
    pub(crate) fn remove_source(&mut self, name: &str, cx: &mut Context<Self>) {
        let mut sources = self.state.draft().global.skill_sources();
        sources.retain(|source| source.name != name || source.path == "~/.bos/skills");
        self.state.draft_mut().global.set_skill_sources(sources);
        cx.notify();
    }

    /// Add the custom directory the form holds to the DRAFT.
    pub(crate) fn add_source(&mut self, cx: &mut Context<Self>) {
        let path = self.skill_add_path.read(cx).value().trim().to_string();
        if path.is_empty() {
            return;
        }
        let typed_name = self.skill_add_name.read(cx).value().trim().to_string();
        let name = if typed_name.is_empty() {
            crate::settings::global::source_name_for(&path)
        } else {
            typed_name
        };
        let mut sources = self.state.draft().global.skill_sources();
        if sources.iter().any(|source| source.path == path) {
            // The same directory twice is one source, so a repeat press does
            // nothing rather than drawing a duplicate card.
            return;
        }
        sources.push(crate::settings::global::SkillSource {
            name,
            path,
            enabled: true,
        });
        self.state.draft_mut().global.set_skill_sources(sources);
        self.skill_add_open = false;
        cx.notify();
    }

    /// The Skills tab: where skills come from and which ones are on.
    fn skills_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let lang = self.state.lang;
        let effective = self.state.draft().effective();
        let resolved = effective.skill_sources.clone();
        let skills = effective.skills.clone();
        let query = self.skill_query.trim().to_string();
        let counts = skill_filter_counts(&skills, &query);
        let mut rows: Vec<AnyElement> = Vec::new();

        if let Some(error) = &self.skills_save_error {
            rows.push(
                div()
                    .debug_selector(|| "skills-save-error".to_string())
                    .child(self.market_banner(tr_args(
                        lang,
                        "settings.skillsSaveError",
                        &[("error", error.clone())],
                    )))
                    .into_any_element(),
            );
        }
        // The same search row the Plugin list and MCP tabs open with; it filters
        // the source rows and the browse-all list alike.
        rows.push(
            self.plugins_search_box(&self.skill_search)
                .mb(px(10.0))
                .into_any_element(),
        );
        rows.push(self.skills_filter(counts, cx));
        rows.push(self.skills_controls(&resolved, skills.len(), cx));

        if self.skills_browse_open {
            rows.extend(self.skills_browse(&skills, &query, cx));
        }
        if self.skills_dirs_open {
            rows.extend(self.skills_dirs(&resolved, cx));
        } else {
            let listed: Vec<&crate::settings::resolve::ResolvedSource> = resolved
                .iter()
                .filter(|source| {
                    query.is_empty()
                        || crate::state::matches(&query, &source.name)
                        || crate::state::matches(&query, &source.path)
                })
                .collect();
            if listed.is_empty() {
                rows.push(
                    txt(tr(lang, "settings.skillsNone"), 12.0, theme::faint())
                        .pb(px(10.0))
                        .into_any_element(),
                );
            } else {
                rows.push(
                    self.plugins_section_header("skills-sources-header", "settings.skillsSources"),
                );
            }
            for source in listed {
                rows.push(self.skill_source_row(source, cx));
            }
        }
        rows
    }

    /// The All / Enabled / Disabled filter under the search field.
    fn skills_filter(&self, counts: [usize; 3], cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let mut segments = div()
            .debug_selector(|| String::from("skills-filter"))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .mb(px(12.0));
        for (filter, count) in [
            (SkillFilter::All, counts[0]),
            (SkillFilter::Enabled, counts[1]),
            (SkillFilter::Disabled, counts[2]),
        ] {
            let selected = self.skill_filter == filter;
            let ink = if selected {
                theme::page()
            } else {
                theme::text()
            };
            let count_ink = if selected {
                theme::page()
            } else {
                theme::faint()
            };
            // The count rides in the debug selector so a test can assert the
            // NUMBER the frame drew, not only the number the model computed.
            let count_selector = format!("{}-count-{count}", filter.id());
            segments = segments.child(
                Self::segment_cell(filter.id(), selected, cx, move |shell| {
                    shell.skill_filter = filter;
                })
                .child(txt(tr(lang, filter.label_key()), 12.0, ink))
                .child(
                    txt(count.to_string(), 11.0, count_ink)
                        .debug_selector(move || count_selector.clone()),
                ),
            );
        }
        segments.into_any_element()
    }

    /// The two disclosure rows above the list, drawn exactly like the plugin
    /// rows they sit beside: icon, title, description and a chevron.
    fn skills_controls(
        &self,
        sources: &[crate::settings::resolve::ResolvedSource],
        total: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .mb(px(8.0))
            .child(self.skills_control(
                "skills-browse",
                tr_args(
                    lang,
                    "settings.skillsBrowseAll",
                    &[("count", total.to_string())],
                ),
                tr(lang, "settings.skillsPick"),
                self.skills_browse_open,
                SkillsControl::Browse,
                cx,
            ))
            .child(self.skills_control(
                "skills-dirs",
                tr_args(
                    lang,
                    "settings.skillsExecutorDirs",
                    &[("count", sources.len().to_string())],
                ),
                tr(lang, "settings.skillsDirsHint"),
                self.skills_dirs_open,
                SkillsControl::Dirs,
                cx,
            ))
            .into_any_element()
    }

    /// One of the pane's two disclosure rows.
    fn skills_control(
        &self,
        id: &'static str,
        label: String,
        description: String,
        open: bool,
        which: SkillsControl,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.plugin_list_row(PluginListRow {
            selector: id.to_string(),
            icon: self.plugin_icon(
                Some(match which {
                    SkillsControl::Browse => IconName::BookOpen,
                    SkillsControl::Dirs => IconName::Folder,
                }),
                None,
                if open {
                    theme::accent()
                } else {
                    theme::muted()
                },
            ),
            title: label,
            title_pill: None,
            description,
            meta: String::new(),
            meta_ink: theme::faint(),
            trailing: icon(
                if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                14.0,
                theme::muted(),
            )
            .into_any_element(),
        })
        .cursor_pointer()
        .on_click(cx.listener(move |this, _event, _window, cx| {
            match which {
                SkillsControl::Browse => {
                    this.skills_browse_open = !this.skills_browse_open;
                }
                SkillsControl::Dirs => this.skills_dirs_open = !this.skills_dirs_open,
            }
            cx.notify();
        }))
        .into_any_element()
    }

    /// "1 skill" / "26 skills", the count label every skills row shares.
    fn skill_count_label(&self, count: usize) -> String {
        let key = if count == 1 {
            "settings.skillsCountOne"
        } else {
            "settings.skillsCount"
        };
        tr_args(self.state.lang, key, &[("count", count.to_string())])
    }

    /// One skill source as a 56px list row: tinted initial, name, state pill,
    /// path, contributed count and the switch. Pressing anywhere on the row
    /// toggles the same draft flag the switch does.
    fn skill_source_row(
        &self,
        source: &crate::settings::resolve::ResolvedSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let initial = source
            .name
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_default();
        let on = source.enabled;
        let missing = !source.exists;
        let mut pills = Vec::new();
        if missing {
            pills.push(self.plugin_pill(
                format!("skills-source-missing-{}", source.name),
                tr(lang, "settings.skillsMissing"),
                theme::warn(),
                None,
            ));
        }
        if !on {
            pills.push(self.plugin_pill(
                format!("skills-source-state-{}", source.name),
                tr(lang, "settings.pluginDisabled"),
                theme::muted(),
                None,
            ));
        }
        let pill = (!pills.is_empty()).then(|| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .children(pills)
                .into_any_element()
        });
        let toggle_name = source.name.clone();
        let toggle = self.switch(
            format!("skills-source-toggle-{}", source.name),
            on,
            true,
            move |shell, _on, cx| shell.toggle_source(&toggle_name, cx),
            cx,
        );
        let row_name = source.name.clone();
        self.plugin_list_row(PluginListRow {
            selector: format!("skills-source-{}", source.name),
            icon: self.plugin_icon(None, Some(initial), source_tint(&source.name)),
            title: source.name.clone(),
            title_pill: pill,
            description: source.path.clone(),
            meta: if missing {
                tr(lang, "settings.skillsMissing")
            } else {
                self.skill_count_label(source.count)
            },
            meta_ink: if missing {
                theme::warn()
            } else {
                theme::faint()
            },
            trailing: toggle,
        })
        .cursor_pointer()
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.toggle_source(&row_name, cx);
        }))
        .into_any_element()
    }

    /// The browse-all disclosure: every discovered skill the search and the
    /// state filter keep, as the same 56px row. The top-level search field and
    /// the segment above it both narrow this list, so there is no second search
    /// box inside the disclosure.
    fn skills_browse(
        &mut self,
        skills: &[DiscoveredSkill],
        query: &str,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let lang = self.state.lang;
        let filter = self.skill_filter;
        let mut rows: Vec<AnyElement> = Vec::new();
        let listed = browse_skills(skills, query, filter);
        if listed.is_empty() {
            let key = if skills.is_empty() {
                "settings.skillsNone"
            } else {
                "settings.skillsNoMatch"
            };
            rows.push(
                txt(tr(lang, key), 12.0, theme::faint())
                    .mb(px(8.0))
                    .into_any_element(),
            );
        }
        for skill in listed {
            let on = skill.enabled;
            let toggle_name = skill.name.clone();
            let toggle = self.switch(
                format!("skills-browse-toggle-{}", skill.name),
                on,
                true,
                move |shell, _on, cx| shell.toggle_skill(&toggle_name, cx),
                cx,
            );
            let row_name = skill.name.clone();
            let source_pill = self.plugin_pill(
                format!("skills-browse-source-{}", skill.name),
                skill.source.clone(),
                theme::muted(),
                None,
            );
            let initial = skill
                .source
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_default();
            rows.push(
                self.plugin_list_row(PluginListRow {
                    selector: format!("skills-browse-{}", skill.name),
                    icon: self.plugin_icon(None, Some(initial), source_tint(&skill.source)),
                    title: skill.name.clone(),
                    title_pill: Some(source_pill),
                    description: skill.description.clone(),
                    meta: String::new(),
                    meta_ink: theme::faint(),
                    trailing: toggle,
                })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.toggle_skill(&row_name, cx);
                }))
                .into_any_element(),
            );
        }
        rows
    }

    /// The executor-dirs disclosure: the same row shape as the source list,
    /// with the switch and the remove control at the far right, then the add
    /// action and its form.
    fn skills_dirs(
        &mut self,
        sources: &[crate::settings::resolve::ResolvedSource],
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let lang = self.state.lang;
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, source) in sources.iter().enumerate() {
            let on = source.enabled;
            let missing = !source.exists;
            let toggle_name = source.name.clone();
            let toggle = self.switch(
                format!("skills-dir-toggle-{index}"),
                on,
                true,
                move |shell, _on, cx| shell.toggle_source(&toggle_name, cx),
                cx,
            );
            let remove_name = source.name.clone();
            let remove = div()
                .id(SharedString::from(format!("skills-dir-remove-{index}")))
                .debug_selector(move || format!("skills-dir-remove-{index}"))
                .h(px(24.0))
                .px(px(8.0))
                .flex()
                .items_center()
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::hover())))
                .child(txt(tr(lang, "settings.skillsRemove"), 11.0, theme::muted()))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.remove_source(&remove_name, cx);
                }));
            let trailing = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(toggle)
                .child(remove)
                .into_any_element();
            let initial = source
                .name
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_default();
            let pill = missing.then(|| {
                self.plugin_pill(
                    format!("skills-dir-missing-{index}"),
                    tr(lang, "settings.skillsMissing"),
                    theme::warn(),
                    None,
                )
            });
            rows.push(
                self.plugin_list_row(PluginListRow {
                    selector: format!("skills-dir-{index}"),
                    icon: self.plugin_icon(None, Some(initial), source_tint(&source.name)),
                    title: source.name.clone(),
                    title_pill: pill,
                    description: source.path.clone(),
                    meta: self.skill_count_label(source.count),
                    meta_ink: theme::faint(),
                    trailing,
                })
                .into_any_element(),
            );
        }
        rows.push(
            div()
                .id("skills-add-toggle")
                .debug_selector(|| "skills-add-toggle".to_string())
                .mt(px(10.0))
                .flex()
                .flex_row()
                .items_center()
                .self_start()
                .gap(px(6.0))
                .h(px(30.0))
                .px(px(12.0))
                .rounded(px(999.0))
                .bg(rgb(theme::new_session_fill()))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::hover())))
                .child(icon(IconName::Plus, 13.0, theme::text()))
                .child(txt(tr(lang, "settings.skillsAdd"), 12.0, theme::text()))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.skill_add_open = !this.skill_add_open;
                    cx.notify();
                }))
                .into_any_element(),
        );
        if self.skill_add_open {
            rows.push(self.skills_add_form(cx));
        }
        rows
    }

    /// The add-custom-dir form: a path and a name, then the write.
    fn skills_add_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        div()
            .mt(px(8.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(12.0))
            .bg(rgb(theme::new_session_fill()))
            .child(self.skills_field(
                "skills-add-path",
                tr(lang, "settings.skillsPath"),
                &self.skill_add_path,
            ))
            .child(self.skills_field(
                "skills-add-name",
                tr(lang, "settings.skillsName"),
                &self.skill_add_name,
            ))
            .child(
                div()
                    .id("skills-add-save")
                    .debug_selector(|| "skills-add-save".to_string())
                    .self_start()
                    .px(px(12.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(rgb(theme::accent()))
                    .cursor_pointer()
                    .child(txt(tr(lang, "settings.skillsAddSave"), 12.0, theme::page()))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.add_source(cx);
                    })),
            )
            .into_any_element()
    }

    /// One labelled field of the add form.
    fn skills_field(
        &self,
        id: &'static str,
        label: String,
        input: &Entity<InputState>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(txt(label, 12.0, theme::muted()).w(px(80.0)))
            .child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || id.to_string())
                    .flex_1()
                    .min_w_0()
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .child(Input::new(input).appearance(false)),
            )
            .into_any_element()
    }

    /// The tab strip the Extensions pane opens with.
    fn plugin_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let pane = section_index("plugins");
        let mut strip = div()
            .debug_selector(|| String::from("plugins-tabs"))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(18.0))
            .mb(px(10.0))
            .border_b_1()
            .border_color(rgb(theme::border_soft()));
        for (tab, key, id) in [
            (0, "settings.pluginsTabs", "plugins-tab-list"),
            (1, "settings.pluginsTabMcp", "plugins-tab-mcp"),
            (2, "settings.pluginsTabSkills", "plugins-tab-skills"),
            (3, "settings.pluginsTabMarket", "plugins-tab-market"),
        ] {
            let selected = self.plugins_tab == tab;
            strip = strip.child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || id.to_string())
                    .pb(px(8.0))
                    .cursor_pointer()
                    .when(selected, |cell| {
                        cell.border_b_2().border_color(rgb(theme::text()))
                    })
                    .child(txt(
                        tr(lang, key),
                        13.0,
                        if selected {
                            theme::text()
                        } else {
                            theme::muted()
                        },
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.plugins_tab = tab;
                        // A tab belongs to the pane, not to a section of its own:
                        // selecting it keeps the dialog on Extensions.
                        if let Some(index) = pane {
                            this.state.settings_section = index;
                        }
                        // The Skills state filter belongs to this visit, not to
                        // the store: reopening the tab starts from All.
                        if tab == 2 {
                            this.skill_filter = SkillFilter::All;
                        }
                        // The market walks local package directories, so it is
                        // read when the tab is first opened, never per frame.
                        if tab == 3 && !this.market_loaded {
                            this.refresh_market(cx);
                        }
                        cx.notify();
                    })),
            );
        }
        strip.into_any_element()
    }

    /// Whether the DRAFT leaves a plugin installed.
    pub(crate) fn plugin_enabled(&self, name: &str) -> bool {
        !self
            .state
            .draft()
            .workspace
            .disabled
            .extensions
            .iter()
            .any(|plugin| plugin == name)
    }

    /// Load one entry into the MCP form, or blank it for a new one.
    fn mcp_fill_form(
        &mut self,
        server: Option<&McpServer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (name, command, args, env, url, headers, http) = match server {
            Some(server) => {
                let (command, args, env, url, headers, http) = match &server.transport {
                    McpTransport::Stdio { command, args, env } => (
                        command.clone(),
                        join_args(args),
                        format_env(env),
                        String::new(),
                        String::new(),
                        false,
                    ),
                    McpTransport::Http { url, headers } => (
                        String::new(),
                        String::new(),
                        String::new(),
                        url.clone(),
                        format_headers(headers),
                        true,
                    ),
                };
                (server.name.clone(), command, args, env, url, headers, http)
            }
            None => (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                false,
            ),
        };
        set(&self.mcp_name, name, window, cx);
        set(&self.mcp_command, command, window, cx);
        set(&self.mcp_args, args, window, cx);
        set_textarea_value(&self.mcp_env, env, window, cx);
        set(&self.mcp_url, url, window, cx);
        set_textarea_value(&self.mcp_headers, headers, window, cx);
        self.mcp_http = http;
    }

    /// Open the MCP form on a blank entry.
    pub(crate) fn mcp_begin_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mcp_fill_form(None, window, cx);
        self.mcp_form_open = true;
        self.mcp_editing = None;
        self.mcp_scope = McpScope::Global;
        self.mcp_refusal = None;
        cx.notify();
    }

    /// Open the MCP form on an existing entry.
    pub(crate) fn mcp_begin_edit(
        &mut self,
        scope: McpScope,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(server) = self
            .state
            .draft()
            .mcp_servers_of(scope)
            .into_iter()
            .find(|server| server.name.eq_ignore_ascii_case(name))
        else {
            return;
        };
        self.mcp_fill_form(Some(&server), window, cx);
        self.mcp_form_open = true;
        self.mcp_editing = Some((scope, server.name.clone()));
        self.mcp_scope = scope;
        self.mcp_refusal = None;
        cx.notify();
    }

    /// Save the form's entry into the draft, or say why it cannot.
    pub(crate) fn mcp_save(&mut self, cx: &mut Context<Self>) {
        let name = self.mcp_name.read(cx).value().trim().to_string();
        let transport = if self.mcp_http {
            McpTransport::Http {
                url: self.mcp_url.read(cx).value().trim().to_string(),
                headers: parse_headers(&self.mcp_headers.read(cx).value()),
            }
        } else {
            let (inline_env, command, inline_args) =
                split_command_line(self.mcp_command.read(cx).value().trim());
            let mut args = inline_args;
            args.extend(split_args(&self.mcp_args.read(cx).value()));
            let mut env = parse_env(&self.mcp_env.read(cx).value());
            for (key, value) in inline_env {
                // The environment field wins: it is where an edit is made.
                if !env.iter().any(|(existing, _)| existing == &key) {
                    env.push((key, value));
                }
            }
            McpTransport::Stdio { command, args, env }
        };
        // An edit keeps the row's enabled state: changing an address must not
        // silently reconnect a server the reader had parked.
        let enabled = match &self.mcp_editing {
            Some((scope, original)) => self
                .state
                .draft()
                .mcp_servers_of(*scope)
                .into_iter()
                .find(|server| server.name.eq_ignore_ascii_case(original))
                .map(|server| server.enabled)
                .unwrap_or(true),
            None => true,
        };
        let server = McpServer {
            name,
            transport,
            enabled,
            scope: self.mcp_scope,
        };
        let outcome = match &self.mcp_editing {
            Some((scope, original)) if *scope == self.mcp_scope => self
                .state
                .draft_mut()
                .update_mcp_server(*scope, original, server),
            Some((scope, original)) => {
                // Moving an entry between documents: validate and add in the
                // target first, so a refusal leaves the original where it was.
                let target = self.mcp_scope;
                let outcome = self.state.draft_mut().add_mcp_server(target, server);
                if outcome.is_ok() {
                    self.state.draft_mut().remove_mcp_server(*scope, original);
                }
                outcome
            }
            None => self
                .state
                .draft_mut()
                .add_mcp_server(self.mcp_scope, server),
        };
        match outcome {
            Ok(()) => {
                self.mcp_form_open = false;
                self.mcp_editing = None;
                self.mcp_refusal = None;
            }
            Err(refusal) => self.mcp_refusal = Some(refusal.key()),
        }
        cx.notify();
    }

    /// Close the MCP form without writing.
    pub(crate) fn mcp_cancel(&mut self, cx: &mut Context<Self>) {
        self.mcp_form_open = false;
        self.mcp_editing = None;
        self.mcp_refusal = None;
        cx.notify();
    }

    /// Drop one server from the document that owns it.
    pub(crate) fn mcp_remove(&mut self, scope: McpScope, name: &str, cx: &mut Context<Self>) {
        self.state.draft_mut().remove_mcp_server(scope, name);
        if self
            .mcp_editing
            .as_ref()
            .is_some_and(|(edited_scope, edited)| {
                *edited_scope == scope && edited.eq_ignore_ascii_case(name)
            })
        {
            self.mcp_form_open = false;
            self.mcp_editing = None;
        }
        cx.notify();
    }

    /// Connect or park one server.
    pub(crate) fn mcp_toggle(&mut self, scope: McpScope, name: &str, cx: &mut Context<Self>) {
        let Some(mut server) = self
            .state
            .draft()
            .mcp_servers_of(scope)
            .into_iter()
            .find(|server| server.name.eq_ignore_ascii_case(name))
        else {
            return;
        };
        server.enabled = !server.enabled;
        let outcome = self
            .state
            .draft_mut()
            .update_mcp_server(scope, name, server);
        self.mcp_refusal = outcome.err().map(|refusal| refusal.key());
        cx.notify();
    }

    /// One cell of the app's segmented control.
    fn segment_cell(
        id: &'static str,
        selected: bool,
        cx: &mut Context<Shell>,
        run: impl Fn(&mut Shell) + 'static,
    ) -> Stateful<Div> {
        div()
            .id(SharedString::from(id))
            .debug_selector(move || id.to_string())
            .h(px(28.0))
            .px(px(10.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .rounded(px(6.0))
            .when(selected, |cell| cell.bg(rgb(theme::accent())))
            .when(!selected, |cell| cell.bg(rgb(theme::hover())))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                run(this);
                cx.notify();
            }))
    }

    /// One segmented transport/scope choice.
    fn mcp_segment(
        &self,
        id: &'static str,
        label: String,
        selected: bool,
        cx: &mut Context<Self>,
        run: impl Fn(&mut Shell) + 'static,
    ) -> AnyElement {
        Self::segment_cell(id, selected, cx, run)
            .child(txt(
                label,
                12.0,
                if selected {
                    theme::page()
                } else {
                    theme::text()
                },
            ))
            .into_any_element()
    }

    /// One MCP server as a 56px list row, the same row the Plugin list draws:
    /// tinted transport square, name, scope pill, transport summary, the live
    /// status in its own colour and the enable switch at the far right.
    fn mcp_row(&self, index: usize, server: &McpServer, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let name = server.name.clone();
        let scope = server.scope;
        // A draft row whose configuration is not the committed one cannot be
        // connected yet, and saying so is what makes the dialog Save legible.
        let pending = !self.state.settings.mcp_servers().iter().any(|committed| {
            committed.name == server.name
                && committed.signature() == server.signature()
                && committed.enabled == server.enabled
        });
        let scope_label = lang.tr(scope.label_key());
        let failure = self.state.mcp.error(&server.name).map(str::to_string);
        let (status_key, ink, meta) = if !server.enabled {
            ("settings.mcpStatusOff", theme::faint(), scope_label)
        } else if pending {
            ("settings.mcpStatusPending", theme::warn(), scope_label)
        } else if failure.is_some() {
            ("settings.mcpStatusFailed", theme::error(), scope_label)
        } else if let Some(count) = self.state.mcp.tool_count(&server.name) {
            let key = if count == 1 {
                "settings.mcpToolCountOne"
            } else {
                "settings.mcpToolCount"
            };
            (
                "settings.mcpStatusConnected",
                theme::success(),
                format!(
                    "{scope_label} · {}",
                    crate::i18n::tr_args(lang, key, &[("count", count.to_string())])
                ),
            )
        } else {
            ("settings.mcpStatusIdle", theme::faint(), scope_label)
        };
        let status = self.plugin_pill(
            format!("mcp-status-{index}"),
            lang.tr(status_key),
            ink,
            None,
        );
        let (glyph, tint) = match &server.transport {
            McpTransport::Stdio { .. } => (IconName::SquareTerminal, theme::accent()),
            McpTransport::Http { .. } => (IconName::Globe, theme::success()),
        };
        let toggle_name = name.clone();
        let toggle = self.switch(
            format!("mcp-toggle-{index}"),
            server.enabled,
            true,
            move |shell, _on, cx| shell.mcp_toggle(scope, &toggle_name, cx),
            cx,
        );
        let open = self.mcp_open.as_deref() == Some(name.as_str());
        let key = name.clone();
        let row = self
            .plugin_list_row(PluginListRow {
                selector: format!("mcp-row-{index}"),
                icon: self.plugin_icon(Some(glyph), None, tint),
                title: name.clone(),
                title_pill: Some(status),
                // A failed row leads with WHY, not with its launch line: the
                // transport is still in the disclosure when it is needed.
                description: failure.unwrap_or_else(|| server.transport_summary()),
                meta,
                meta_ink: theme::faint(),
                trailing: toggle,
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _event, _window, cx| {
                if this.mcp_open.as_deref() == Some(key.as_str()) {
                    this.mcp_open = None;
                } else {
                    this.mcp_open = Some(key.clone());
                }
                cx.notify();
            }));
        let mut block = div().flex().flex_col().mb(px(8.0)).child(row);
        if open {
            block = block.child(self.mcp_detail(index, server, cx));
        }
        block.into_any_element()
    }

    /// The disclosure under an MCP row: identity, the exact tools the model can
    /// call, and the two destructive edits kept out of the resting row.
    fn mcp_detail(&self, index: usize, server: &McpServer, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let name = server.name.clone();
        let scope = server.scope;
        let mut lines = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(rgb(theme::new_session_fill()));
        let status = if !server.enabled {
            lang.tr("settings.mcpStatusOff")
        } else if self.state.mcp.error(&server.name).is_some() {
            lang.tr("settings.mcpStatusFailed")
        } else if self.state.mcp.tool_count(&server.name).is_some() {
            lang.tr("settings.mcpStatusConnected")
        } else {
            lang.tr("settings.mcpStatusIdle")
        };
        lines = lines
            .child(self.settings_detail_line("settings.mcpName", server.name.clone()))
            .child(self.settings_detail_line("settings.mcpTransport", server.transport_summary()))
            .child(self.settings_detail_line("settings.mcpScope", lang.tr(scope.label_key())))
            .child(self.settings_detail_line("settings.mcpStatus", status));
        if let Some(error) = self.state.mcp.error(&server.name) {
            lines = lines.child(
                div()
                    .debug_selector(|| format!("mcp-error-{index}"))
                    .child(txt(error.to_string(), 11.0, theme::error()).line_height(px(15.0))),
            );
        }
        if server.enabled {
            match self.state.mcp.tool_names(&server.name) {
                Some(tools) if tools.is_empty() => {
                    lines = lines.child(txt(lang.tr("settings.mcpNoTools"), 11.0, theme::faint()));
                }
                Some(tools) => {
                    lines = lines.child(txt(lang.tr("settings.mcpTools"), 11.0, theme::faint()));
                    let mut grid = div().flex().flex_row().flex_wrap().gap(px(4.0));
                    for tool in tools {
                        grid = grid.child(
                            div()
                                .h(px(18.0))
                                .px(px(6.0))
                                .flex()
                                .items_center()
                                .rounded(px(4.0))
                                .bg(rgb(theme::hover()))
                                .child(
                                    txt(tool, 11.0, theme::text()).font_family(theme::code_font()),
                                ),
                        );
                    }
                    lines = lines.child(grid);
                }
                None => {}
            }
        }
        let edit_name = name.clone();
        let edit = div()
            .id(SharedString::from(format!("mcp-edit-{index}")))
            .debug_selector(move || format!("mcp-edit-{index}"))
            .h(px(26.0))
            .px(px(10.0))
            .flex()
            .items_center()
            .rounded(px(7.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(txt(lang.tr("settings.mcpEdit"), 11.0, theme::text()))
            .on_click(cx.listener(move |this, _event, window, cx| {
                this.mcp_begin_edit(scope, &edit_name, window, cx);
            }));
        let remove_name = name.clone();
        let remove = div()
            .id(SharedString::from(format!("mcp-remove-{index}")))
            .debug_selector(move || format!("mcp-remove-{index}"))
            .h(px(26.0))
            .px(px(10.0))
            .flex()
            .items_center()
            .rounded(px(7.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(txt(lang.tr("settings.mcpDelete"), 11.0, theme::error()))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.mcp_remove(scope, &remove_name, cx);
            }));
        lines = lines.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(edit)
                .child(remove),
        );
        div()
            .id(SharedString::from(format!("mcp-detail-{index}")))
            .debug_selector(move || format!("mcp-detail-{index}"))
            .mb(px(8.0))
            .child(lines)
            .into_any_element()
    }

    /// The form that adds or edits one server.
    fn mcp_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let transport = {
            let mut row = div().flex().flex_row().gap(px(4.0));
            row = row.child(self.mcp_segment(
                "mcp-transport-stdio",
                lang.tr("settings.mcpStdio"),
                !self.mcp_http,
                cx,
                |this| this.mcp_http = false,
            ));
            row = row.child(self.mcp_segment(
                "mcp-transport-http",
                lang.tr("settings.mcpHttp"),
                self.mcp_http,
                cx,
                |this| this.mcp_http = true,
            ));
            row.into_any_element()
        };
        let scope = {
            let mut row = div().flex().flex_row().gap(px(4.0));
            for (value, id, key) in [
                (
                    McpScope::Global,
                    "mcp-scope-global",
                    "settings.mcpScopeGlobal",
                ),
                (
                    McpScope::Workspace,
                    "mcp-scope-workspace",
                    "settings.mcpScopeWorkspace",
                ),
            ] {
                let selected = self.mcp_scope == value;
                row = row.child(
                    self.mcp_segment(id, lang.tr(key), selected, cx, move |this| {
                        this.mcp_scope = value;
                    }),
                );
            }
            row.into_any_element()
        };
        let mut fields = div().flex().flex_col().gap(px(12.0));
        fields = fields
            .child(self.editor_field(
                "settings.mcpName",
                self.editor_input(&self.mcp_name, "mcp-field-name".to_string()),
            ))
            .child(self.editor_field("settings.mcpTransport", transport));
        if self.mcp_http {
            fields = fields
                .child(self.editor_field(
                    "settings.mcpUrl",
                    self.editor_input(&self.mcp_url, "mcp-field-url".to_string()),
                ))
                .child(self.editor_field(
                    "settings.mcpHeaders",
                    self.editor_textarea(&self.mcp_headers, "mcp-field-headers".to_string()),
                ));
        } else {
            fields = fields
                .child(self.editor_field(
                    "settings.mcpCommand",
                    self.editor_input(&self.mcp_command, "mcp-field-command".to_string()),
                ))
                .child(self.editor_field(
                    "settings.mcpArgs",
                    self.editor_input(&self.mcp_args, "mcp-field-args".to_string()),
                ))
                .child(self.editor_field(
                    "settings.mcpEnv",
                    self.editor_textarea(&self.mcp_env, "mcp-field-env".to_string()),
                ));
        }
        fields = fields.child(self.editor_field("settings.mcpScope", scope));
        let save = div()
            .id("mcp-save")
            .debug_selector(|| "mcp-save".to_string())
            .h(px(28.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .rounded(px(6.0))
            .bg(rgb(theme::accent()))
            .cursor_pointer()
            .child(txt(lang.tr("settings.mcpSave"), 12.0, theme::page()))
            .on_click(cx.listener(|this, _event, _window, cx| this.mcp_save(cx)));
        let cancel = div()
            .id("mcp-cancel")
            .debug_selector(|| "mcp-cancel".to_string())
            .h(px(28.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .rounded(px(6.0))
            .bg(rgb(theme::hover()))
            .cursor_pointer()
            .child(txt(lang.tr("settings.cancel"), 12.0, theme::text()))
            .on_click(cx.listener(|this, _event, _window, cx| this.mcp_cancel(cx)));
        let actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(save)
            .child(cancel);
        let mut card = div()
            .debug_selector(|| "mcp-form".to_string())
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .rounded(px(12.0))
            .bg(rgb(theme::new_session_fill()))
            .child(fields)
            .child(actions);
        if let Some(key) = self.mcp_refusal {
            card = card.child(self.settings_note(key, true));
        }
        card.into_any_element()
    }

    /// The MCP tab's body in the Plugin list's own shape: a full-width search
    /// row with the primary Add action, then one 56px row per server, then the
    /// open form.
    fn mcp_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let lang = self.state.lang;
        let mut rows: Vec<AnyElement> = Vec::new();
        let servers = self.state.draft().mcp_servers();
        let query = self.mcp_query.trim().to_string();
        let listed: Vec<(usize, &McpServer)> = servers
            .iter()
            .enumerate()
            .filter(|(_, server)| {
                query.is_empty()
                    || crate::state::matches(&query, &server.name)
                    || crate::state::matches(&query, &server.transport_summary())
                    || crate::state::matches(&query, &lang.tr(server.scope.label_key()))
            })
            .collect();
        rows.push(
            div()
                .mb(px(16.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(self.plugins_search_box(&self.mcp_search)),
                )
                .child(
                    div()
                        .id("mcp-add")
                        .debug_selector(|| "mcp-add".to_string())
                        .h(px(34.0))
                        .px(px(14.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .rounded(px(999.0))
                        .bg(rgb(theme::accent()))
                        .cursor_pointer()
                        .hover(|style| style.opacity(0.9))
                        .child(icon(IconName::Plus, 12.0, theme::page()))
                        .child(txt(lang.tr("settings.mcpAdd"), 12.0, theme::page()))
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.mcp_begin_add(window, cx);
                        })),
                )
                .into_any_element(),
        );
        if servers.is_empty() {
            rows.push(
                txt(lang.tr("settings.mcpEmpty"), 13.0, theme::muted())
                    .pb(px(1.0))
                    .into_any_element(),
            );
        } else if listed.is_empty() {
            rows.push(
                txt(tr(lang, "settings.noMatchingPlugins"), 13.0, theme::muted())
                    .pb(px(1.0))
                    .into_any_element(),
            );
        }
        for (index, server) in listed {
            rows.push(self.mcp_row(index, server, cx));
        }
        if self.mcp_form_open {
            rows.push(self.mcp_form(cx));
        }
        rows
    }

    /// The MCP view's fallback render arm.
    fn section_mcp(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        self.plugins_tab = 1;
        self.section_builtin_plugins(cx)
    }

    /// Archived sessions, restored in place.
    fn section_archived(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let archived: Vec<(String, String, String)> = self
            .state
            .store
            .archived()
            .into_iter()
            .map(|session| {
                (
                    session.id.clone(),
                    session.title.clone(),
                    crate::state::age(session.updated_at),
                )
            })
            .collect();
        let mut rows: Vec<AnyElement> = Vec::new();
        if archived.is_empty() {
            rows.push(
                txt(
                    tr(self.state.lang, "settings.archivedEmpty"),
                    13.0,
                    theme::muted(),
                )
                .into_any_element(),
            );
        }
        for (index, (id, title, when)) in archived.into_iter().enumerate() {
            let restore = id.clone();
            let control = div()
                .id(SharedString::from(format!("restore-row-{index}")))
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(theme::border()))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::hover())))
                .child(txt(
                    tr(self.state.lang, "settings.restore"),
                    theme::CHIP_SIZE,
                    theme::text(),
                ))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.state.unarchive_session(&restore);
                    cx.notify();
                }));
            rows.push(
                self.settings_control_row(
                    "settings.archived",
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(txt(title, 13.0, theme::text()).flex_1())
                        .child(txt(when, theme::CHIP_SIZE, theme::faint()))
                        .child(control),
                ),
            );
        }
        ("settings.archived-sessions", "settings.archivedEmpty", rows)
    }

    /// Workspaces: which one roots this window's tools.
    fn section_workspaces(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let active = self.state.draft().global.general.active_workspace.clone();
        let workspaces: Vec<(String, String, String)> = self
            .state
            .draft()
            .global
            .workspaces
            .iter()
            .map(|workspace| {
                (
                    workspace.id.clone(),
                    workspace.name.clone(),
                    workspace.root.clone(),
                )
            })
            .collect();
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, (id, name, root)) in workspaces.into_iter().enumerate() {
            let selected = id == active;
            let pick = id.clone();
            let control = div()
                .id(SharedString::from(format!("ws-pick-{index}")))
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(if selected {
                    theme::accent()
                } else {
                    theme::border()
                }))
                .bg(rgb(if selected {
                    theme::accent()
                } else {
                    theme::page()
                }))
                .cursor_pointer()
                .hover(|s| {
                    s.bg(rgb(if selected {
                        theme::accent()
                    } else {
                        theme::hover()
                    }))
                })
                .child(txt(
                    if selected {
                        tr(self.state.lang, "settings.active")
                    } else {
                        tr(self.state.lang, "settings.use")
                    },
                    theme::CHIP_SIZE,
                    if selected {
                        theme::page()
                    } else {
                        theme::text()
                    },
                ))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.state.draft_mut().global.general.active_workspace = pick.clone();
                    cx.notify();
                }));
            rows.push(
                self.settings_control_row(
                    "settings.workspace",
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .child(txt(name, 13.0, theme::text()).flex_1())
                                .child(control),
                        )
                        .child(txt(root, 12.0, theme::faint())),
                ),
            );
        }
        rows.push(self.settings_note("settings.workspacesHint", false));
        (
            "settings.global.workspaces",
            "settings.workspacesHint",
            rows,
        )
    }

    /// Context: the send-side ceiling.
    fn section_context(
        &self,
        cx: &mut Context<Shell>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let rows = vec![self.input_row(
            "settings.budget",
            None,
            &self.settings_inputs.budget,
            Field::Budget,
            cx,
        )];
        ("settings.context", "settings.contextHint", rows)
    }

    /// Vault: the admin-key store, locked or unlocked.
    fn section_vault(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (&'static str, &'static str, Vec<AnyElement>) {
        let lang = self.state.lang;
        let exists = self.state.vault.exists();
        let unlocked = self.state.vault.is_unlocked();
        let app_access = self.state.vault.is_app_available();
        let mut rows: Vec<AnyElement> = Vec::new();
        if unlocked {
            rows.extend(self.vault_unlocked_rows(cx));
        } else {
            rows.push(self.settings_note("settings.vaultExplain", false));
            if self.vault_busy {
                rows.push(self.settings_note("settings.vaultBusy", false));
            } else if exists {
                rows.push(self.editor_field(
                    "settings.vaultPassphrase",
                    self.editor_input(
                        &self.vault_inputs.passphrase,
                        "vault-passphrase".to_string(),
                    ),
                ));
                rows.push(self.vault_button(
                    "vault-unlock",
                    "settings.vaultUnlock",
                    true,
                    Shell::vault_unlock,
                    cx,
                ));
                rows.push(self.settings_note(
                    if app_access {
                        "settings.vaultAdminLockedHint"
                    } else {
                        "settings.vaultLockedHint"
                    },
                    false,
                ));
            } else {
                rows.push(self.editor_field(
                    "settings.vaultPassphrase",
                    self.editor_input(
                        &self.vault_inputs.passphrase,
                        "vault-passphrase".to_string(),
                    ),
                ));
                rows.push(self.editor_field(
                    "settings.vaultConfirm",
                    self.editor_input(&self.vault_inputs.confirm, "vault-confirm".to_string()),
                ));
                rows.push(self.vault_strength_note(cx));
                rows.push(self.vault_button(
                    "vault-create",
                    "settings.vaultCreate",
                    true,
                    Shell::vault_create,
                    cx,
                ));
                rows.push(self.settings_note("settings.vaultCreateHint", true));
            }
        }
        // The refusal leads the pane: a wrong passphrase or an unreadable file
        // is the first thing the reader must see, not a line past the list.
        if let Some(key) = self.vault_error {
            rows.insert(
                0,
                div()
                    .debug_selector(|| "vault-error".to_string())
                    .pb(px(10.0))
                    .child(txt(tr(lang, key), 12.0, theme::error()))
                    .into_any_element(),
            );
        }
        ("settings.vault", "settings.vaultHint", rows)
    }

    /// The strength note under a create's two passphrase fields.
    fn vault_strength_note(&self, cx: &mut Context<Self>) -> AnyElement {
        let passphrase = self.vault_inputs.passphrase.read(cx).value().to_string();
        let length = passphrase.chars().count();
        let (key, colour) = if length < 12 {
            ("settings.vaultStrengthShort", theme::warn())
        } else if length < 20 {
            ("settings.vaultStrengthFair", theme::muted())
        } else {
            ("settings.vaultStrengthStrong", theme::success())
        };
        txt(tr(self.state.lang, key), 12.0, colour).into_any_element()
    }

    /// A masked control button of the Vault pane.
    fn vault_button(
        &self,
        id: &'static str,
        label: &'static str,
        primary: bool,
        action: fn(&mut Shell, &mut Window, &mut Context<Shell>),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .h(px(32.0))
            .px(px(14.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .border_1()
            .border_color(rgb(if primary {
                theme::accent()
            } else {
                theme::border()
            }))
            .bg(rgb(if primary {
                theme::accent()
            } else {
                theme::page()
            }))
            .hover(|style| style.opacity(0.9))
            .child(txt(
                tr(self.state.lang, label),
                13.0,
                if primary {
                    theme::page()
                } else {
                    theme::text()
                },
            ))
            .on_click(cx.listener(move |this, _event, window, cx| action(this, window, cx)))
            .into_any_element()
    }

    /// The unlocked state's status line and its Lock now control.
    fn vault_status_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let count = self
            .state
            .vault
            .entries()
            .map(|rows| rows.len())
            .unwrap_or(0);
        hairline_bottom(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .pb(px(10.0))
                .border_color(rgb(theme::border_soft()))
                .child(icon(IconName::Lock, 14.0, theme::success()))
                .child(txt(
                    tr(self.state.lang, "settings.vaultUnlocked"),
                    13.0,
                    theme::text(),
                ))
                .child(txt(
                    tr_args(
                        self.state.lang,
                        "settings.vaultEntryCount",
                        &[("count", count.to_string())],
                    ),
                    12.0,
                    theme::faint(),
                ))
                .child(div().flex_1())
                .child(self.vault_button(
                    "vault-lock",
                    "settings.vaultLock",
                    false,
                    Shell::vault_lock,
                    cx,
                )),
        )
        .into_any_element()
    }

    /// The unlocked state: the entry list and the add row.
    fn vault_unlocked_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let lang = self.state.lang;
        let entries = self.state.vault.entries().unwrap_or_default();
        let mut rows: Vec<AnyElement> = Vec::with_capacity(entries.len() + 3);
        rows.push(self.vault_status_row(cx));
        rows.push(
            div()
                .pt(px(14.0))
                .pb(px(4.0))
                .child(txt(
                    tr_args(
                        lang,
                        "settings.vaultEntries",
                        &[("count", entries.len().to_string())],
                    ),
                    12.0,
                    theme::muted(),
                ))
                .into_any_element(),
        );
        if entries.is_empty() {
            rows.push(self.settings_note("settings.vaultEmpty", false));
        }
        for entry in entries {
            rows.push(self.vault_entry_row(&entry.name, entry.created, cx));
        }
        rows.push(self.vault_add_block(cx));
        rows
    }

    /// One entry: its name and date, a masked or revealed value, and its
    /// controls.
    fn vault_entry_row(&self, name: &str, created: u64, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let revealed = self.vault_revealed.as_deref() == Some(name);
        let owned = name.to_string();
        let owned_copy = name.to_string();
        let owned_delete = name.to_string();
        let reveal_label = if revealed {
            "settings.vaultHide"
        } else {
            "settings.vaultReveal"
        };
        let controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .id(SharedString::from(format!("vault-reveal-{name}")))
                    .debug_selector({
                        let selector = format!("vault-reveal-{name}");
                        move || selector.clone()
                    })
                    .cursor_pointer()
                    .child(txt(tr(lang, reveal_label), 12.0, theme::muted()))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.vault_revealed = if this.vault_revealed.as_deref() == Some(&owned) {
                            None
                        } else {
                            Some(owned.clone())
                        };
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id(SharedString::from(format!("vault-copy-{name}")))
                    .debug_selector({
                        let selector = format!("vault-copy-{name}");
                        move || selector.clone()
                    })
                    .cursor_pointer()
                    .child(txt(tr(lang, "settings.vaultCopy"), 12.0, theme::muted()))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.vault_copy(&owned_copy, cx);
                    })),
            )
            .child(
                div()
                    .id(SharedString::from(format!("vault-delete-{name}")))
                    .debug_selector({
                        let selector = format!("vault-delete-{name}");
                        move || selector.clone()
                    })
                    .cursor_pointer()
                    .child(txt(tr(lang, "settings.vaultDelete"), 12.0, theme::error()))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.vault_confirm_delete = Some(owned_delete.clone());
                        cx.notify();
                    })),
            );
        let head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(
                txt(name.to_string(), 13.0, theme::text())
                    .font_family("monospace")
                    .flex_1()
                    .min_w_0(),
            )
            // An entry that recorded no instant draws no "created" label at
            // all, rather than dating it 1970.
            .when(!vault_stamp(created).is_empty(), |head| {
                head.child(txt(
                    tr_args(
                        lang,
                        "settings.vaultCreated",
                        &[("when", vault_stamp(created))],
                    ),
                    11.0,
                    theme::faint(),
                ))
            })
            .child(controls);
        let mut row = div().flex().flex_col().gap(px(8.0)).py(px(10.0));
        if revealed {
            let value = self
                .state
                .vault
                .resolve(name)
                .map(|secret| secret.as_str().to_string())
                .unwrap_or_default();
            row = row.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(rgb(theme::border()))
                            .bg(rgb(theme::page()))
                            .child(
                                txt(value, 12.0, theme::text())
                                    .font_family("monospace")
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis(),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("vault-reveal-copy-{name}")))
                            .debug_selector({
                                let selector = format!("vault-reveal-copy-{name}");
                                move || selector.clone()
                            })
                            .cursor_pointer()
                            .child(icon(IconName::Copy, 14.0, theme::muted()))
                            .on_click(cx.listener({
                                let copied = name.to_string();
                                move |this, _event, _window, cx| {
                                    this.vault_copy(&copied, cx);
                                }
                            })),
                    ),
            );
        } else {
            row = row.child(txt("••••••••", 12.0, theme::faint()).font_family("monospace"));
        }
        hairline_bottom(row.border_color(rgb(theme::border_soft())).child(head)).into_any_element()
    }

    /// The add-entry block under the list.
    fn vault_add_block(&self, cx: &mut Context<Self>) -> AnyElement {
        hairline_top(
            div()
                .mt(px(6.0))
                .pt(px(14.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .border_color(rgb(theme::border_soft()))
                .child(
                    txt(
                        tr(self.state.lang, "settings.vaultAddTitle"),
                        13.0,
                        theme::text(),
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .child(self.editor_field(
                    "settings.vaultName",
                    self.editor_input(&self.vault_inputs.name, "vault-entry-name".to_string()),
                ))
                .child(self.editor_field(
                    "settings.vaultValue",
                    self.editor_input(&self.vault_inputs.value, "vault-entry-value".to_string()),
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(self.vault_button(
                            "vault-add",
                            "settings.vaultAdd",
                            true,
                            Shell::vault_add,
                            cx,
                        ))
                        .child(txt(
                            tr(self.state.lang, "settings.vaultNameHint"),
                            12.0,
                            theme::faint(),
                        )),
                ),
        )
        .into_any_element()
    }

    /// Create the vault from the two passphrase fields.
    fn vault_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.vault_busy {
            return;
        }
        let passphrase = zeroize::Zeroizing::new(
            self.vault_inputs
                .passphrase
                .read(cx)
                .value()
                .trim()
                .to_string(),
        );
        let confirm = zeroize::Zeroizing::new(
            self.vault_inputs
                .confirm
                .read(cx)
                .value()
                .trim()
                .to_string(),
        );
        if passphrase.is_empty() {
            self.vault_error = Some("settings.vaultPassphraseRequired");
            cx.notify();
            return;
        }
        if *passphrase != *confirm {
            self.vault_error = Some("settings.vaultMismatch");
            cx.notify();
            return;
        }
        self.run_vault_op(move |vault| vault.create(&passphrase), window, cx);
    }

    /// Unlock the vault with the passphrase field.
    fn vault_unlock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.vault_busy {
            return;
        }
        let passphrase = zeroize::Zeroizing::new(
            self.vault_inputs
                .passphrase
                .read(cx)
                .value()
                .trim()
                .to_string(),
        );
        if passphrase.is_empty() {
            self.vault_error = Some("settings.vaultPassphraseRequired");
            cx.notify();
            return;
        }
        self.run_vault_op(move |vault| vault.unlock(&passphrase), window, cx);
    }

    /// Drop the derived key and every decrypted value.
    fn vault_lock(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.vault.is_unlocked() {
            return;
        }
        self.state.vault.lock();
        self.vault_revealed = None;
        self.vault_error = None;
        self.state
            .notice(tr(self.state.lang, "settings.vaultLockedNotice").to_string());
        cx.notify();
    }

    /// Write the add row's entry to the vault.
    fn vault_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.vault_inputs.name.read(cx).value().trim().to_string();
        let value = zeroize::Zeroizing::new(self.vault_inputs.value.read(cx).value().to_string());
        if name.is_empty() || value.is_empty() {
            self.vault_error = Some("settings.vaultEntryRequired");
            cx.notify();
            return;
        }
        match self.state.vault.put(&name, &value) {
            Ok(()) => {
                self.vault_error = None;
                self.vault_inputs
                    .name
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.vault_inputs
                    .value
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.state
                    .notice(tr(self.state.lang, "settings.vaultAdded").to_string());
            }
            Err(error) => {
                self.vault_error = Some(error.locale_key());
            }
        }
        cx.notify();
    }

    fn web_search_key_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = zeroize::Zeroizing::new(
            self.settings_inputs
                .web_search_key
                .read(cx)
                .value()
                .trim()
                .to_string(),
        );
        if value.is_empty() {
            self.web_search_key_error = Some("settings.webSearchKeyRequired");
            cx.notify();
            return;
        }
        match self.state.vault.put(crate::vault::WEB_SEARCH_KEY, &value) {
            Ok(()) => {
                self.web_search_key_error = None;
                self.settings_inputs
                    .web_search_key
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.state
                    .notice(tr(self.state.lang, "settings.webSearchKeySaved").to_string());
            }
            Err(error) => self.web_search_key_error = Some(error.locale_key()),
        }
        cx.notify();
    }

    /// Copy one entry's value to the clipboard.
    fn vault_copy(&mut self, name: &str, cx: &mut Context<Self>) {
        match self.state.vault.get(name) {
            Ok(secret) => {
                cx.write_to_clipboard(ClipboardItem::new_string(secret.as_str().to_string()));
                self.state
                    .notice(tr(self.state.lang, "settings.vaultCopied").to_string());
                self.vault_error = None;
            }
            Err(error) => {
                self.vault_error = Some(error.locale_key());
                let why = tr(self.state.lang, error.locale_key());
                self.state.notice(why);
            }
        }
        cx.notify();
    }

    /// Remove the entry the confirmation names.
    fn vault_delete(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.vault_confirm_delete.clone() else {
            return;
        };
        self.vault_confirm_delete = None;
        match self.state.vault.remove(&name) {
            Ok(removed) => {
                if self.vault_revealed.as_deref() == Some(&name) {
                    self.vault_revealed = None;
                }
                self.vault_error = None;
                if removed {
                    self.state
                        .notice(tr(self.state.lang, "settings.vaultRemoved").to_string());
                }
            }
            Err(error) => self.vault_error = Some(error.locale_key()),
        }
        cx.notify();
    }

    /// Run a key derivation off the view thread.
    fn run_vault_op(
        &mut self,
        op: impl FnOnce(&mut crate::vault::Vault) -> Result<(), crate::vault::VaultError>
        + Send
        + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut vault = std::mem::replace(&mut self.state.vault, crate::vault::Vault::disabled());
        let (tx, rx) = async_channel::bounded(1);
        self.state.runner.rt().spawn(async move {
            let outcome = op(&mut vault);
            let _ = tx.send((vault, outcome)).await;
        });
        self.vault_busy = true;
        self.vault_error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.vault_busy = false;
                match outcome {
                    Ok((vault, Ok(()))) => {
                        this.state.vault = vault;
                        this.vault_error = None;
                        for input in [&this.vault_inputs.passphrase, &this.vault_inputs.confirm] {
                            input.update(cx, |state, cx| state.set_value("", window, cx));
                        }
                    }
                    Ok((vault, Err(error))) => {
                        this.state.vault = vault;
                        this.vault_error = Some(error.locale_key());
                    }
                    // The task went away without answering; the vault is locked
                    // rather than half-open, and the pane can try again.
                    Err(_) => this.vault_error = Some("settings.vaultIo"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Choose the vault entry a provider reads its API key from.
    pub(crate) fn choose_provider_vault_key(
        &mut self,
        id: &str,
        entry: Option<&str>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.set_provider_api_key_vault(id, entry);
        cx.notify();
    }

    /// Choose the vault entry the add card will land on its new provider.
    pub(crate) fn choose_add_vault_key(
        &mut self,
        entry: Option<&str>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_key_vault = entry
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        cx.notify();
    }

    /// The vault delete confirmation, drawn over the settings panel.
    pub(crate) fn render_vault_delete(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let name = self.vault_confirm_delete.clone().unwrap_or_default();
        let confirm = div()
            .id("vault-delete-confirm")
            .debug_selector(|| String::from("vault-delete-confirm"))
            .px(px(16.0))
            .h(px(30.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .bg(rgb(theme::accent()))
            .hover(|style| style.opacity(0.9))
            .child(txt(
                tr(lang, "settings.vaultDeleteConfirm"),
                13.0,
                theme::page(),
            ))
            .on_click(cx.listener(|this, _event, window, cx| {
                this.vault_delete(window, cx);
            }));
        let cancel = div()
            .id("vault-delete-cancel")
            .debug_selector(|| String::from("vault-delete-cancel"))
            .px(px(16.0))
            .h(px(30.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .border_1()
            .border_color(rgb(theme::border()))
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(txt(tr(lang, "settings.cancel"), 13.0, theme::text()))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.vault_confirm_delete = None;
                cx.notify();
            }));
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .bg(rgba(0x0F1115CC))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .debug_selector(|| String::from("vault-delete-dialog"))
                    .w(px(460.0))
                    .p(px(18.0))
                    .rounded(px(12.0))
                    .bg(rgb(theme::page()))
                    .border_1()
                    .border_color(rgb(theme::border_strong()))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(txt(
                        crate::i18n::tr_with(lang, "settings.vaultDeleteTitle", &name),
                        15.0,
                        theme::text(),
                    ))
                    .child(txt(
                        tr(lang, "settings.vaultDeleteDescription"),
                        12.5,
                        theme::muted(),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap(px(8.0))
                            .child(cancel)
                            .child(confirm),
                    ),
            )
            .into_any_element()
    }
}

/// The preset's network policy in human terms, for the Details pane.
fn preset_network_text(
    egress: &Option<Vec<String>>,
    web_search: Option<bool>,
    lang: Lang,
) -> String {
    let base = match egress {
        None => tr(lang, "settings.presetInheritNetwork").to_string(),
        Some(entries) => {
            let rules = EgressRuleSet::parse(entries);
            if rules.is_empty() {
                tr(lang, "settings.presetNoNetwork").to_string()
            } else {
                let mut parts: Vec<String> = Vec::new();
                parts.extend(rules.addresses);
                parts.extend(rules.hosts);
                let mut text = parts.join(", ");
                if !rules.ports.is_empty() {
                    let ports: Vec<String> = rules.ports.iter().map(u16::to_string).collect();
                    text = format!(
                        "{text} · {}: {}",
                        tr(lang, "settings.presetNetworkPorts"),
                        ports.join(", ")
                    );
                }
                text
            }
        }
    };
    match web_search {
        Some(true) => format!("{base} · {}", tr(lang, "settings.presetWebSearch")),
        _ => base,
    }
}
/// One policy module's pane line: its stable id, origin and trust state.
pub(crate) fn policy_module_head(lang: Lang, module: &agent::policy::PolicyModuleInfo) -> String {
    let origin = match module.origin {
        agent::policy::PolicyOrigin::Builtin => tr(lang, "settings.policyModuleBuiltin"),
        agent::policy::PolicyOrigin::Workspace => tr(lang, "settings.policyModuleWorkspace"),
        agent::policy::PolicyOrigin::Extension => tr(lang, "settings.policyModuleExtension"),
    };
    let trust = if module.trusted {
        tr(lang, "settings.policyModuleTrusted")
    } else {
        tr(lang, "settings.policyModuleUntrusted")
    };
    format!("{} · {origin} · {trust}", module.id)
}

/// The network reach actually in force, in the language the pane draws.
fn resolved_egress_text(reach: &crate::preset_catalogue::EgressReach, lang: Lang) -> String {
    use crate::preset_catalogue::EgressReach;
    match reach {
        EgressReach::Unknown => tr(lang, "settings.presetEgressUnknown").to_string(),
        EgressReach::DenyAll => tr(lang, "settings.presetNoNetwork").to_string(),
        EgressReach::Unrestricted => tr(lang, "settings.presetEgressUnrestricted").to_string(),
        EgressReach::Rules {
            entries,
            workspace_restricted,
        } => {
            let text = entries.join(", ");
            if *workspace_restricted {
                format!("{text} · {}", tr(lang, "settings.presetEgressIntersected"))
            } else {
                text
            }
        }
    }
}

/// The preset card sandbox line, in the language the pane draws.
pub(crate) fn preset_sandbox_text(
    sandbox: Option<crate::settings::global::SandboxChoice>,
    widens: bool,
    overridden: bool,
    lang: Lang,
) -> String {
    use crate::settings::global::SandboxChoice;
    if widens {
        return tr(lang, "settings.presetSandboxWidens").to_string();
    }
    if overridden {
        return format!(
            "{}: {}",
            tr(lang, "settings.presetSandboxLabel"),
            tr(lang, "settings.presetSandboxOverridden")
        );
    }
    let value = match sandbox {
        Some(SandboxChoice::Heel) => tr(lang, "settings.presetSandboxHeel").to_string(),
        Some(SandboxChoice::Off) => tr(lang, "settings.presetSandboxOff").to_string(),
        None => tr(lang, "settings.presetSandboxInherit").to_string(),
    };
    format!("{}: {value}", tr(lang, "settings.presetSandboxLabel"))
}

/// Format a unix timestamp as 'YYYY-MM-DD HH:MM UTC'.
fn vault_stamp(created: u64) -> String {
    if created == 0 {
        return String::new();
    }
    let seconds = created as i64;
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        of_day / 3_600,
        (of_day % 3_600) / 60
    )
}

/// The calendar date a count of days since 1970-01-01 names.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

#[cfg(test)]
mod capacity_tests {
    use super::parse_capacity;

    /// The reference documents a capacity as a number with an optional K or M
    /// suffix, so the field accepts both spellings of the same window.
    #[test]
    fn a_capacity_takes_a_k_or_m_suffix() {
        assert_eq!(parse_capacity("131072"), Some(131_072));
        assert_eq!(parse_capacity("128K"), Some(131_072));
        assert_eq!(parse_capacity("128k"), Some(131_072));
        assert_eq!(parse_capacity("1M"), Some(1_048_576));
        assert_eq!(parse_capacity(" 32 K "), Some(32_768));
    }

    /// Junk and empty input keep the setting rather than writing a zero window,
    /// which would make the context share meaningless.
    #[test]
    fn a_bad_capacity_is_refused() {
        assert_eq!(parse_capacity(""), None);
        assert_eq!(parse_capacity("many"), None);
        assert_eq!(parse_capacity("K"), None);
    }

    /// A stored unix timestamp reads as the civil date the row shows.
    #[test]
    fn a_vault_timestamp_reads_as_a_date() {
        assert_eq!(super::vault_stamp(0), "", "an absent instant has no date");
        assert_eq!(super::vault_stamp(1), "1970-01-01 00:00 UTC");
        assert_eq!(super::vault_stamp(1_700_000_000), "2023-11-14 22:13 UTC");
        assert_eq!(super::vault_stamp(951_782_400), "2000-02-29 00:00 UTC");
    }
}

/// The preset Details network line, in both locales and in human terms.
#[cfg(test)]
mod network_tests {
    use super::preset_network_text;
    use crate::i18n::Lang;

    fn text(egress: &Option<Vec<String>>, web_search: Option<bool>, locale: &str) -> String {
        preset_network_text(egress, web_search, Lang::from_locale(locale))
    }

    /// An absent field is the inherit state, in both locales.
    #[test]
    fn an_absent_field_reads_as_inheritance() {
        assert_eq!(text(&None, None, "en"), "Inherit the workspace allowlist");
        assert_eq!(text(&None, None, "zh"), "继承工作区允许列表");
    }

    /// A declared empty list is deny-all, in both locales, and it is NOT the
    /// same string as inheritance.
    #[test]
    fn a_declared_empty_list_reads_as_deny_all() {
        let empty = Some(Vec::new());
        assert_eq!(text(&empty, None, "en"), "Deny all");
        assert_eq!(text(&empty, None, "zh"), "全部拒绝");
        assert_ne!(
            text(&empty, None, "en"),
            text(&None, None, "en"),
            "deny-all and inherit must not read the same"
        );
    }

    /// A declared list shows the exact hosts and ports, classified through the
    /// same parser the policy reads, in both locales.
    #[test]
    fn a_declared_list_shows_the_exact_hosts_and_ports() {
        let list = Some(vec![
            "203.0.113.7".to_string(),
            "api.example.test".to_string(),
            "443".to_string(),
        ]);
        assert_eq!(
            text(&list, None, "en"),
            "203.0.113.7, api.example.test · ports: 443"
        );
        assert_eq!(
            text(&list, None, "zh"),
            "203.0.113.7, api.example.test · 端口: 443"
        );
    }

    /// Hosted web search is a separate axis and is named only when granted, so
    /// \"Deny all\" is never misread as \"no search either\".
    #[test]
    fn hosted_search_is_named_beside_the_local_policy() {
        assert_eq!(
            text(&Some(Vec::new()), Some(true), "en"),
            "Deny all · Web search"
        );
        assert_eq!(
            text(&None, Some(true), "zh"),
            "继承工作区允许列表 · 网页搜索"
        );
        assert_eq!(
            text(&Some(Vec::new()), Some(false), "en"),
            "Deny all",
            "hosted search off adds nothing to read"
        );
    }

    /// The SHIPPED roster through the same path the card renders: Standard, PTC
    /// and Creator inherit the workspace reach because they keep the shell and
    /// the MCP servers; Read-only denies all local egress because every tool it
    /// keeps only reads the workspace. Both locales, so a translation cannot
    /// quietly turn \"Deny all\" into something else.
    #[test]
    fn the_shipped_roster_renders_its_declared_network_policy() {
        use crate::settings::global::GlobalSettings;
        let presets = GlobalSettings::default();
        for id in ["standard", "ptc", "creator"] {
            let preset = presets.preset(id).expect("a shipped preset");
            assert_eq!(
                preset.egress, None,
                "{id} keeps network-using tools, so it inherits the workspace reach"
            );
            assert_eq!(
                preset.web_search,
                Some(true),
                "{id} allows web search by default, stated rather than inherited"
            );
            assert_eq!(
                text(&preset.egress, preset.web_search, "en"),
                "Inherit the workspace allowlist · Web search",
                "{id}"
            );
            assert_eq!(
                text(&preset.egress, preset.web_search, "zh"),
                "继承工作区允许列表 · 网页搜索",
                "{id}"
            );
        }
        let read_only = presets.preset("read-only").expect("read-only");
        assert_eq!(
            read_only.egress,
            Some(Vec::new()),
            "read-only declares an empty reach, not an absent one"
        );
        // Search is LOCAL access now, so a deny-all preset cannot also claim
        // it: the grant is declined, not inherited and silently refused.
        assert_eq!(
            read_only.web_search,
            Some(false),
            "read-only declines the search grant it cannot carry"
        );
        assert_eq!(
            text(&read_only.egress, read_only.web_search, "en"),
            "Deny all",
            "local egress denied, and no search grant beside it"
        );
        assert_eq!(
            text(&read_only.egress, read_only.web_search, "zh"),
            "全部拒绝"
        );
    }
}

/// The model and context labels are the strings measured off the reference own
/// models package, in both locales; the Chinese keeps the protocol names.
#[cfg(test)]
mod label_tests {
    fn tr(locale: &str, key: &'static str) -> String {
        crate::i18n::tr(crate::i18n::Lang::from_locale(locale), key)
    }

    /// A provider is named by its own name, its shipped family, or its id — and
    /// never by its endpoint.
    #[test]
    fn a_provider_is_named_by_its_name_not_its_endpoint() {
        use crate::ui::settings::provider_label;
        assert_eq!(
            provider_label("nvidia", None),
            "NVIDIA",
            "a shipped family is named by the catalog's own label"
        );
        assert_eq!(
            provider_label("nvidia", Some("My Relay")),
            "My Relay",
            "the name the tree carries wins"
        );
        assert_eq!(
            provider_label("nvidia", Some("   ")),
            "NVIDIA",
            "a blank name is absence, not a name"
        );
        assert_eq!(
            provider_label("my-relay", None),
            "my-relay",
            "an unknown id names itself"
        );
        for id in ["deepseek", "openai", "anthropic", "nvidia", "openrouter"] {
            let label = provider_label(id, None);
            assert!(
                !label.contains("://"),
                "{id} is named by a name, not by a URL (got {label})"
            );
        }
    }

    /// The persona row names the document the complete switch edits.
    #[test]
    fn the_persona_owner_label_follows_the_persona_in_force() {
        use crate::i18n::Lang;
        use crate::settings::Settings;
        use crate::settings::global::Preset;
        use crate::ui::settings::persona_owner_label;

        let mut settings = Settings::default();
        settings.workspace.agent.system_prompt = "workspace persona".to_string();
        let effective = settings.effective();
        assert_eq!(
            persona_owner_label(&effective, &settings.global, Lang::En),
            "Workspace"
        );

        settings.global.presets.insert(
            "terse".to_string(),
            Preset {
                name: Some("Terse".to_string()),
                system_prompt: Some("Be terse.".to_string()),
                ..Preset::default()
            },
        );
        settings.global.default_preset = "terse".to_string();
        let effective = settings.effective();
        assert_eq!(
            persona_owner_label(&effective, &settings.global, Lang::En),
            "Preset: Terse",
            "the preset's own name names it"
        );

        // No declared name: the id names it, the way the roster does.
        settings.global.presets.get_mut("terse").unwrap().name = None;
        let effective = settings.effective();
        assert_eq!(
            persona_owner_label(&effective, &settings.global, Lang::En),
            "Preset: terse"
        );

        // A blank persona is no persona: the workspace owns the row again.
        settings
            .global
            .presets
            .get_mut("terse")
            .unwrap()
            .system_prompt = Some("   ".to_string());
        let effective = settings.effective();
        assert_eq!(
            persona_owner_label(&effective, &settings.global, Lang::En),
            "Workspace"
        );
    }

    #[test]
    fn the_measured_labels_are_the_ones_drawn() {
        assert_eq!(tr("en", "settings.apiMode"), "API protocol");
        assert_eq!(tr("en", "settings.apiChat"), "OpenAI Chat Completions");
        assert_eq!(tr("en", "settings.apiResponses"), "OpenAI Responses");
        assert_eq!(tr("en", "settings.apiAnthropic"), "Anthropic Messages");
        assert_eq!(tr("zh", "settings.apiAnthropic"), "Anthropic Messages");
        assert_eq!(tr("en", "settings.budget"), "Context window");
        assert_eq!(tr("zh", "settings.budget"), "上下文窗口");
        assert_eq!(tr("zh", "settings.apiAuto"), "提供商默认");
        assert_eq!(tr("zh", "settings.apiChat"), "OpenAI Chat Completions");
    }

    /// The source control's label names the chosen vault entry, and is the
    /// affordance when nothing is chosen.
    #[test]
    fn the_vault_source_label_names_the_entry() {
        use crate::i18n::Lang;
        use crate::ui::settings::vault_source_label;
        assert_eq!(
            vault_source_label(Lang::En, Some("keys/work")),
            "vault: keys/work"
        );
        assert_eq!(vault_source_label(Lang::En, None), "Choose from vault");
        let zh = vault_source_label(Lang::Zh, Some("keys/work"));
        assert!(zh.contains("keys/work"), "the id survives translation");
        assert_ne!(zh, "Choose from vault", "the value is translated");
    }
}

#[cfg(test)]
mod federation_tests {
    use super::Shell;
    use crate::i18n::Lang;

    /// The peer line shortens the node id and reports the trust state and the
    /// grant count, in both languages.
    #[test]
    fn the_peer_line_shortens_the_id_and_reports_grants() {
        let trusted = crate::state::FederationPeerView {
            node: "abcdefghijklmnop".to_string(),
            name: None,
            state: "trusted".to_string(),
            grants: 2,
        };
        let line = Shell::federation_peer_line(Lang::En, &trusted);
        assert!(line.contains("abcdefghij"), "{line}");
        assert!(!line.contains("klmnop"), "the id is shortened: {line}");
        assert!(line.contains("trusted"), "{line}");
        assert!(line.contains('2'), "{line}");

        let revoked = crate::state::FederationPeerView {
            node: "peer-x".to_string(),
            name: Some("studio-mac".to_string()),
            state: "revoked".to_string(),
            grants: 0,
        };
        let line = Shell::federation_peer_line(Lang::Zh, &revoked);
        assert!(line.contains("已撤销"), "{line}");
        assert!(line.contains("studio-mac"), "{line}");
    }
    #[test]
    fn the_federation_row_names_the_node_or_that_it_is_off() {
        let off = Shell::federation_text(Lang::En, None, false, None);
        assert!(off.contains("Federation"), "{off}");
        assert!(off.contains("not running"), "{off}");

        let on = Shell::federation_text(Lang::En, Some(("abc12345", 2, 7, 1)), true, None);
        assert!(on.contains("abc12345"), "{on}");
        assert!(on.contains('2') && on.contains('7'), "{on}");
        assert!(on.contains('1'), "the active delegation count: {on}");

        let last =
            Shell::federation_text(Lang::En, None, false, Some(("resource", "quota_exceeded")));

        let enabled = Shell::federation_text(Lang::En, None, true, None);
        assert!(enabled.contains("Enabled"), "{enabled}");
        assert!(last.contains("last:"), "{last}");
        assert!(last.contains("quota_exceeded"), "{last}");
    }

    /// A node on a non-default profile says so in the same row: two instances
    /// on one machine must be tellable apart without a terminal.
    #[test]
    fn the_federation_row_names_a_non_default_profile() {
        let en = Shell::federation_profile_suffix(Lang::En, "work");
        assert_eq!(en, "profile work");
        let zh = Shell::federation_profile_suffix(Lang::Zh, "work");
        assert!(zh.contains("work"), "{zh}");
        assert!(zh.contains("节点配置"), "{zh}");
    }
}

#[cfg(test)]
mod default_model_tests {
    use super::{default_model_label, default_model_matches};
    use crate::i18n::Lang;

    /// The closed control names the default, or says there is none; the provider
    /// is part of the label because two providers can carry the same nickname.
    #[test]
    fn the_control_label_names_the_default_or_says_there_is_none() {
        let mut settings = crate::settings::Settings::default();
        assert_eq!(default_model_label(&settings, Lang::En), "No default");
        settings
            .global
            .add_provider("p", "", "https://p.example/v1", &[]);
        let _ = settings.global.add_model("p", "m", "M", "p/m", "");
        settings.global.default_model = Some(crate::settings::global::ModelRef {
            provider: "p".to_string(),
            model: "m".to_string(),
        });
        assert_eq!(default_model_label(&settings, Lang::En), "p · M");
    }

    /// The filter keeps only rows whose visible label contains the query, and
    /// drops a provider group that has nothing left.
    #[test]
    fn the_filter_keeps_only_matching_rows() {
        let mut settings = crate::settings::Settings::default();
        settings
            .global
            .add_provider("p", "", "https://p.example/v1", &[]);
        let _ = settings.global.add_model("p", "glm", "GLM", "p/glm", "");
        let _ = settings.global.add_model("p", "kimi", "Kimi", "p/kimi", "");

        let all = default_model_matches(&settings, "", "");
        assert_eq!(all.len(), 1, "one provider group");
        assert_eq!(all[0].rows.len(), 2, "both models");

        let filtered = default_model_matches(&settings, "kimi", "");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].rows.len(), 1);
        assert_eq!(filtered[0].rows[0].1.model, "kimi");

        assert!(
            default_model_matches(&settings, "nothing", "").is_empty(),
            "a provider with no matching model is dropped"
        );
        assert_eq!(
            default_model_matches(&settings, "KIMI", "").len(),
            1,
            "the filter is case-insensitive"
        );
    }
}
