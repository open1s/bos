//! TOML agent configuration and the builder that turns it into an Agent.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use zenoh::Session as ZenohSession;

use crate::agent::{Agent, AgentConfig};
use crate::error::AgentError;
use crate::tools::{FunctionTool, Tool};

/// A tool declaration in a TOML agent config.
#[derive(Debug, Deserialize, Clone)]
pub struct TomlToolRef {
    /// Tool name.
    pub name: String,
    /// Optional tool description.
    pub description: Option<String>,
    /// Optional JSON schema for the tool arguments.
    pub schema: Option<serde_json::Value>,
}

/// Agent configuration as read from TOML.
#[derive(Debug, Deserialize, Clone)]
pub struct TomlAgentConfig {
    /// Agent name.
    pub name: String,
    /// Model identifier in `vendor/model` form.
    pub model: String,
    /// LLM API base URL.
    pub base_url: String,
    /// LLM API key.
    pub api_key: String,
    /// System prompt.
    #[serde(default = "default_system_prompt")]
    pub system_prompt: String,
    /// Sampling temperature.
    #[serde(default = "default_temperature")]
    pub temperature: f32,
    /// Optional completion token cap.
    pub max_tokens: Option<u32>,
    /// Per-request timeout in seconds.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// Optional retry budget for a transient provider failure.
    #[serde(default)]
    pub max_retries: Option<u32>,
    /// Optional ReAct step cap.
    pub max_steps: Option<usize>,
    /// Optional API mode, `chat` or `responses`.
    #[serde(default)]
    pub api_mode: Option<String>,
    /// Optional reasoning effort for reasoning models.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Optional tool declarations.
    #[serde(default)]
    pub tools: Option<Vec<TomlToolRef>>,
}

fn default_system_prompt() -> String {
    crate::agent::agentic::DEFAULT_SYSTEM_PROMPT.to_string()
}

fn default_temperature() -> f32 {
    0.7
}

fn default_timeout() -> u64 {
    60
}

impl From<TomlAgentConfig> for AgentConfig {
    fn from(t: TomlAgentConfig) -> Self {
        Self {
            name: t.name,
            model: t.model,
            base_url: t.base_url,
            api_key: t.api_key,
            system_prompt: t.system_prompt,
            // The TOML surface has no complete-persona flag; a host that needs
            // the reference's sole-section arm sets it on the AgentConfig.
            persona_complete: false,
            temperature: t.temperature,
            max_tokens: t.max_tokens,
            timeout_secs: t.timeout_secs,
            max_retries: t.max_retries.unwrap_or(3),
            max_steps: t.max_steps.unwrap_or(10),
            // The TOML surface has no compaction budget yet; the direct builder
            // (`AgentConfig::compaction_input_tokens`) is how a host sets it.
            compaction_input_tokens: AgentConfig::default().compaction_input_tokens,
            // The TOML surface has no tool-output cap yet; the direct builder
            // (`AgentConfig::tool_output_cap`) is how a host sets it.
            tool_output_cap: 0,
            // A TOML agent config carries no switch for these yet; the host sets
            // the fields on the AgentConfig it builds directly.
            web_search: false,
            parallel_tool_calls: false,
            api_mode: t.api_mode.unwrap_or_default(),
            reasoning_effort: t.reasoning_effort,
            circuit_breaker: None,
            rate_limit: None,
            // TOML-configured agents run single-endpoint for now; the
            // fallback chain is added programmatically or via Settings.
            fallbacks: Vec::new(),
        }
    }
}

/// Builds an [`Agent`] from TOML configuration and extra tools.
pub struct TomlAgentBuilder {
    config: TomlAgentConfig,
    tools: Vec<Arc<dyn Tool>>,
}

impl TomlAgentBuilder {
    /// Parse a TOML agent configuration.
    pub fn from_toml(toml_str: &str) -> Result<Self, AgentError> {
        let config: TomlAgentConfig = toml::from_str(toml_str)
            .map_err(|e| AgentError::Config(format!("TOML parse error: {}", e)))?;
        Ok(Self {
            config,
            tools: Vec::new(),
        })
    }

    /// Parse a TOML agent configuration from a file.
    pub fn from_file(path: &Path) -> Result<Self, AgentError> {
        let content =
            std::fs::read_to_string(path).map_err(|e| AgentError::Config(e.to_string()))?;
        Self::from_toml(&content)
    }

    /// Add a tool to the agent being built.
    pub fn with_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// DeepSeek natively supports the Responses API; default to it unless the
    /// config explicitly selects chat.
    fn deepseek_api_mode_default(model: &str, explicit: Option<&str>) -> Option<&'static str> {
        if explicit.is_none() && model.split('/').next() == Some("deepseek") {
            Some("responses")
        } else {
            None
        }
    }

    /// Construct the agent and register every configured tool.
    pub async fn build(self, _session: Option<Arc<ZenohSession>>) -> Result<Agent, AgentError> {
        let mut config: AgentConfig = self.config.clone().into();
        if tokio::runtime::Handle::try_current().is_ok() {
            config = tokio::task::spawn_blocking(move || {
                apply_model_defaults(&mut config);
                config
            })
            .await
            .map_err(|e| AgentError::Config(format!("config read task failed: {e}")))?;
        } else {
            apply_model_defaults(&mut config);
        }

        // DeepSeek natively supports the Responses API; default to it unless
        // the config explicitly selects chat.
        if let Some(mode) =
            Self::deepseek_api_mode_default(&config.model, self.config.api_mode.as_deref())
        {
            config.api_mode = mode.to_string();
        }

        let mut agent = Agent::from_config(config);

        for tool in self.tools {
            agent.try_add_tool(tool)?;
        }

        if let Some(toml_tools) = self.config.tools {
            for toml_tool in toml_tools {
                if let Some(schema) = toml_tool.schema {
                    let tool = Arc::new(FunctionTool::new(
                        &toml_tool.name,
                        toml_tool.description.as_deref().unwrap_or("Tool"),
                        schema,
                        |_args| Ok(serde_json::json!("tool not yet implemented")),
                    ));
                    agent.try_add_tool(tool)?;
                }
            }
        }

        Ok(agent)
    }
}

/// Applies per-model defaults from a home config's `[llm.*]` sections to the
/// given agent config. A section is matched when its `model` field equals
/// `config.model` exactly. The section's `api_mode`/`reasoning_effort` values
/// override any agent-level setting (model always wins).
pub fn apply_model_defaults_from(config: &mut AgentConfig, home: &serde_json::Value) {
    let Some(llm) = home.get("llm") else {
        return;
    };
    let Some(sections) = llm.as_object() else {
        return;
    };
    for section in sections.values() {
        let Some(model) = section.get("model").and_then(|v| v.as_str()) else {
            continue;
        };
        if model != config.model {
            continue;
        }
        if let Some(api_mode) = section.get("api_mode").and_then(|v| v.as_str()) {
            config.api_mode = api_mode.to_string();
        }
        if let Some(effort) = section.get("reasoning_effort").and_then(|v| v.as_str()) {
            config.reasoning_effort = Some(effort.to_string());
        }
    }
}

/// Provider registry shipped by the Agent host.
///
/// Contains the core built-in adapters (`deterministic`, `mock`, `http`) plus
/// the optional Jev and SystemOne/Nemotron (`nemotron`, `systemone`) protocol
/// adapters as selectable plugins. The core runtime
/// registry itself never bundles Jev; hosts that want a different decision
/// model register their own adapter and pass the registry to
/// [`decision_runtime_from_value_with_registry`].
pub fn default_decision_registry() -> react::decision::DecisionProviderRegistry {
    let mut registry = react::decision::DecisionProviderRegistry::with_builtins();
    if let Err(error) = registry.register_adapter(react::decision::JevProviderAdapter) {
        log::debug!("optional Jev decision adapter was not registered: {error}");
    }
    for kind in ["nemotron", "systemone"] {
        if let Err(error) =
            registry.register_adapter(react::decision::SystemOneProviderAdapter::new(kind))
        {
            log::debug!("SystemOne decision adapter `{kind}` was not registered: {error}");
        }
    }
    registry
}

/// Builds the optional Decision Intelligence runtime from a loaded config tree.
pub fn decision_runtime_from_value(
    home: &serde_json::Value,
) -> Result<react::decision::DecisionRuntimeState, AgentError> {
    decision_runtime_from_value_with_registry(home, &default_decision_registry())
}

/// Builds the optional Decision Intelligence runtime with a host-supplied
/// adapter registry, so deployments can plug in their own decision model
/// providers (local, remote, extension-contributed).
pub fn decision_runtime_from_value_with_registry(
    home: &serde_json::Value,
    registry: &react::decision::DecisionProviderRegistry,
) -> Result<react::decision::DecisionRuntimeState, AgentError> {
    react::decision::DecisionRuntime::from_config_with_registry(home.get("decision"), registry)
        .map_err(|error| AgentError::Config(format!("invalid [decision] configuration: {error}")))
}

/// Loads the home config and applies per-model `[llm.*]` defaults to the given
/// agent config. No-op when no config is discoverable.
pub fn apply_model_defaults(config: &mut AgentConfig) {
    let mut loader = config::loader::ConfigLoader::new().discover();
    if let Ok(home) = loader.load_sync() {
        apply_model_defaults_from(config, &home);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentConfig;

    #[test]
    fn applies_model_defaults_by_exact_model_match() {
        let home = serde_json::json!({
            "llm": {
                "deepseek": {
                    "model": "nvidia/deepseek-ai/deepseek-v4-flash",
                    "base_url": "http://127.0.0.1:11436/v1",
                    "api_key": "1234560",
                    "api_mode": "responses",
                    "reasoning_effort": "high"
                },
                "other": {
                    "model": "nvidia/other/model",
                    "api_mode": "chat"
                }
            }
        });

        let mut config = AgentConfig {
            model: "nvidia/deepseek-ai/deepseek-v4-flash".to_string(),
            api_mode: "chat".to_string(),
            reasoning_effort: Some("low".to_string()),
            ..Default::default()
        };

        apply_model_defaults_from(&mut config, &home);

        assert_eq!(config.api_mode, "responses");
        assert_eq!(config.reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn unmatched_model_keeps_agent_defaults() {
        let home = serde_json::json!({
            "llm": {
                "deepseek": {
                    "model": "nvidia/deepseek-ai/deepseek-v4-flash",
                    "api_mode": "responses",
                    "reasoning_effort": "high"
                }
            }
        });

        let mut config = AgentConfig {
            model: "openai/gpt-4o".to_string(),
            api_mode: "chat".to_string(),
            reasoning_effort: Some("low".to_string()),
            ..Default::default()
        };

        apply_model_defaults_from(&mut config, &home);

        assert_eq!(config.api_mode, "chat");
        assert_eq!(config.reasoning_effort.as_deref(), Some("low"));
    }

    #[test]
    fn missing_home_sections_is_noop() {
        let home = serde_json::json!({ "global_model": {} });

        let mut config = AgentConfig {
            model: "nvidia/deepseek-ai/deepseek-v4-flash".to_string(),
            api_mode: "chat".to_string(),
            reasoning_effort: None,
            ..Default::default()
        };

        apply_model_defaults_from(&mut config, &home);

        assert_eq!(config.api_mode, "chat");
        assert_eq!(config.reasoning_effort, None);
    }

    const BUILT_TOML: &str = "\nname = \"built\"\nmodel = \"mock/test-model\"\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key = \"\"\nmax_steps = 3\n";

    #[tokio::test]
    async fn build_loads_defaults_off_the_runtime_thread() {
        let agent = TomlAgentBuilder::from_toml(BUILT_TOML)
            .expect("valid toml")
            .build(None)
            .await
            .expect("build succeeds");
        assert_eq!(agent.config().name, "built");
        assert_eq!(agent.config().max_steps, 3);
    }

    /// Build must not require a Tokio runtime: hosts may drive it from a
    /// plain executor, where spawn_blocking is unavailable.
    #[test]
    fn build_works_without_a_tokio_runtime() {
        let agent = futures::executor::block_on(
            TomlAgentBuilder::from_toml(BUILT_TOML)
                .expect("valid toml")
                .build(None),
        )
        .expect("build succeeds");
        assert_eq!(agent.config().name, "built");
    }

    #[test]
    fn deepseek_defaults_to_responses_unless_explicit() {
        assert_eq!(
            TomlAgentBuilder::deepseek_api_mode_default("deepseek/deepseek-v4-flash", None),
            Some("responses")
        );
        assert_eq!(
            TomlAgentBuilder::deepseek_api_mode_default("openai/gpt-4o", None),
            None
        );
        assert_eq!(
            TomlAgentBuilder::deepseek_api_mode_default("deepseek/deepseek-v4-flash", Some("chat")),
            None
        );
    }
    #[test]
    fn decision_runtime_config_gates_provider_creation_and_reports_errors() {
        let disabled = super::decision_runtime_from_value(&serde_json::json!({})).expect("absent");
        assert!(!disabled.is_enabled());
        let disabled = super::decision_runtime_from_value(&serde_json::json!({
            "decision": { "enabled": false, "provider": { "kind": "unknown" } }
        }))
        .expect("disabled ignores provider settings");
        assert!(!disabled.is_enabled());

        let invalid = super::decision_runtime_from_value(&serde_json::json!({
            "decision": { "enabled": true }
        }));
        assert!(matches!(invalid, Err(crate::AgentError::Config(_))));
        let unknown = super::decision_runtime_from_value(&serde_json::json!({
            "decision": { "enabled": true, "provider": { "kind": "oracle" } }
        }));
        assert!(
            matches!(unknown, Err(crate::AgentError::Config(_))),
            "unknown provider kind is a config diagnostic"
        );

        let enabled = super::decision_runtime_from_value(&serde_json::json!({
            "decision": { "enabled": true, "provider": { "kind": "deterministic" } }
        }))
        .expect("builtin deterministic adapter");
        assert!(enabled.is_enabled());

        let jev = super::decision_runtime_from_value(&serde_json::json!({
            "decision": {
                "enabled": true,
                "provider": {
                    "kind": "jev",
                    "endpoint": "http://127.0.0.1:9999/decision",
                    "model_id": "jev-decider"
                }
            }
        }))
        .expect("optional Jev plugin is selectable in the host registry");
        assert!(jev.is_enabled());

        let nemotron = super::decision_runtime_from_value(&serde_json::json!({
            "decision": {
                "enabled": true,
                "provider": {
                    "kind": "nemotron",
                    "url": "https://integrate.api.nvidia.com/v1/systemone",
                    "model_id": "nvidia/nemotron-3.5-decision-8b",
                    "api_key": "test-key"
                }
            }
        }))
        .expect("SystemOne/Nemotron plugin is selectable in the host registry");
        assert!(nemotron.is_enabled());

        let core_only = react::decision::DecisionProviderRegistry::with_builtins();
        let core_jev = super::decision_runtime_from_value_with_registry(
            &serde_json::json!({
                "decision": {
                    "enabled": true,
                    "provider": {
                        "kind": "jev",
                        "endpoint": "http://127.0.0.1:9999/decision",
                        "model_id": "jev-decider"
                    }
                }
            }),
            &core_only,
        );
        assert!(
            core_jev.is_err(),
            "core registry does not bundle Jev by default"
        );

        let provider = std::sync::Arc::new(crate::agent::agentic::LlmProvider::new());
        let agent = crate::agent::Agent::new(crate::agent::AgentConfig::default(), provider)
            .with_decision_runtime(&disabled);
        assert!(!agent.has_decision_hooks());
        let provider = std::sync::Arc::new(crate::agent::agentic::LlmProvider::new());
        let agent = crate::agent::Agent::new(crate::agent::AgentConfig::default(), provider)
            .with_decision_runtime(&enabled);
        assert!(agent.has_decision_hooks());
        assert!(agent.decision_runtime().is_some());
    }
}
