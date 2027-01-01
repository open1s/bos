//! `[decision]` configuration parsing and the pluggable provider adapter
//! registry.
//!
//! The core knows nothing about any specific decision model: provider kinds
//! are registered as [`DecisionProviderAdapter`] implementations (built-in
//! deterministic/mock, optional Jev adapter, or host/extension adapters for
//! any local or remote model service). Provider-specific options are validated
//! by the registered adapter, not by the core config parser.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Map, Value};
use thiserror::Error;

use super::evaluator::AdoptionMode;
use super::journal::JournalConfig;
use super::provider::{
    DecisionProvider, DecisionProviderRouter, DeterministicProvider, MockProvider,
    ProviderRouterConfig,
};
use super::types::DecisionError;

/// Configuration error for an explicitly enabled decision section. Distinct
/// from runtime provider outages.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DecisionConfigError {
    /// The decision section is not a table.
    #[error("decision configuration must be a table")]
    NotATable,
    /// A field had the wrong type or value.
    #[error("decision configuration field `{field}`: {reason}")]
    InvalidField {
        /// Dotted field path.
        field: String,
        /// Why it is invalid.
        reason: String,
    },
    /// A required field is missing.
    #[error("decision configuration is missing required field `{field}`")]
    MissingField {
        /// Dotted field path.
        field: String,
    },
    /// A field is not recognized.
    #[error("decision configuration has unknown field `{field}`")]
    UnknownField {
        /// Dotted field path.
        field: String,
    },
    /// The provider kind is not registered.
    #[error("decision provider kind `{kind}` is not registered (registered kinds: {})", registered.join(", "))]
    UnknownProvider {
        /// The unknown kind.
        kind: String,
        /// Kinds currently registered.
        registered: Vec<String>,
    },
}

impl From<DecisionConfigError> for DecisionError {
    fn from(error: DecisionConfigError) -> Self {
        DecisionError::Config(error.to_string())
    }
}

/// Provider-specific configuration. `kind` selects a registered
/// [`DecisionProviderAdapter`]; `options` are the adapter's own settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    /// Registered adapter kind, e.g. `deterministic`, `mock` or a host kind.
    pub kind: String,
    /// Adapter-specific options (the provider table minus `kind`).
    pub options: Map<String, Value>,
}

/// Extension seam for decision model providers.
///
/// Implement this trait to plug any decision model (local, remote, custom
/// protocol, extension-contributed) into the runtime configuration:
/// the adapter validates its own options and builds a [`DecisionProvider`].
pub trait DecisionProviderAdapter: Send + Sync {
    /// Configuration kind this adapter handles.
    fn kind(&self) -> &str;
    /// Human-readable description shown in diagnostics.
    fn description(&self) -> &str;
    /// Validate adapter-specific options before any provider is constructed.
    fn validate(&self, config: &ProviderConfig) -> Result<(), DecisionConfigError>;
    /// Build the provider. Called only after validation and only when the
    /// decision section is explicitly enabled.
    fn create(&self, config: &ProviderConfig) -> Result<Arc<dyn DecisionProvider>, DecisionError>;
}

/// Registry of provider adapters keyed by configuration kind.
#[derive(Default, Clone)]
pub struct DecisionProviderRegistry {
    adapters: BTreeMap<String, Arc<dyn DecisionProviderAdapter>>,
}

impl DecisionProviderRegistry {
    /// Empty registry; no provider kind can be configured until one is added.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registry with the core built-in adapters: `deterministic`, `mock` and
    /// the generic JSON-over-HTTP adapter (`http`, configured with `url` /
    /// `api_key` or `api_key_env`).
    ///
    /// Protocol-specific adapters such as Jev are deliberately not bundled
    /// here; hosts register the adapters they choose to ship.
    pub fn with_builtins() -> Self {
        let mut registry = Self::new();
        registry
            .register(Arc::new(DeterministicProviderAdapter))
            .expect("deterministic adapter is unique");
        registry
            .register(Arc::new(
                crate::decision::adapters::llm::LlmDecisionProviderAdapter,
            ))
            .expect("llm adapter is unique");
        registry
            .register(Arc::new(MockProviderAdapter))
            .expect("mock adapter is unique");
        registry
            .register(Arc::new(
                crate::decision::adapters::http_json::HttpJsonProviderAdapter,
            ))
            .expect("http adapter is unique");
        registry
    }

    /// Register one adapter; duplicate kinds are rejected.
    pub fn register(
        &mut self,
        adapter: Arc<dyn DecisionProviderAdapter>,
    ) -> Result<(), DecisionError> {
        let kind = adapter.kind().to_string();
        if kind.trim().is_empty() {
            return Err(DecisionError::Config(
                "provider adapter kind must not be empty".into(),
            ));
        }
        if self.adapters.contains_key(&kind) {
            return Err(DecisionError::Config(format!(
                "decision provider kind `{kind}` is already registered"
            )));
        }
        self.adapters.insert(kind, adapter);
        Ok(())
    }

    /// Register a concrete adapter type.
    pub fn register_adapter<A: DecisionProviderAdapter + 'static>(
        &mut self,
        adapter: A,
    ) -> Result<(), DecisionError> {
        self.register(Arc::new(adapter))
    }

    /// Registered kinds, sorted.
    pub fn kinds(&self) -> Vec<String> {
        self.adapters.keys().cloned().collect()
    }

    /// Look up one adapter.
    pub fn adapter(&self, kind: &str) -> Option<Arc<dyn DecisionProviderAdapter>> {
        self.adapters.get(kind).cloned()
    }

    /// Validate provider options with the adapter registered for its kind.
    pub fn validate(&self, config: &ProviderConfig) -> Result<(), DecisionConfigError> {
        let Some(adapter) = self.adapters.get(&config.kind) else {
            return Err(DecisionConfigError::UnknownProvider {
                kind: config.kind.clone(),
                registered: self.kinds(),
            });
        };
        adapter.validate(config)
    }

    /// Construct the provider for validated configuration.
    pub fn create(
        &self,
        config: &ProviderConfig,
    ) -> Result<Arc<dyn DecisionProvider>, DecisionError> {
        let adapter = self.adapter(&config.kind).ok_or_else(|| {
            DecisionError::Config(
                DecisionConfigError::UnknownProvider {
                    kind: config.kind.clone(),
                    registered: self.kinds(),
                }
                .to_string(),
            )
        })?;
        adapter.validate(config)?;
        adapter.create(config)
    }

    /// Validate configuration and build the provider router.
    pub fn build_router(
        &self,
        config: &DecisionConfig,
    ) -> Result<DecisionProviderRouter, DecisionError> {
        let Some(provider_config) = &config.provider else {
            return Err(DecisionError::Config(
                "decision configuration is enabled but has no provider".into(),
            ));
        };
        let provider = self.create(provider_config)?;
        Ok(DecisionProviderRouter::new(
            vec![provider],
            config.router.clone(),
        ))
    }
}

/// Built-in deterministic rules adapter (`kind = "deterministic"`).
pub struct DeterministicProviderAdapter;

impl DecisionProviderAdapter for DeterministicProviderAdapter {
    fn kind(&self) -> &str {
        "deterministic"
    }

    fn description(&self) -> &str {
        "deterministic local rules provider"
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), DecisionConfigError> {
        expect_option_keys(&config.options, &["id", "preference"], "provider")?;
        optional_option_string(&config.options, "id", "provider")?;
        let preference = optional_string_list(&config.options, "preference", "provider")?;
        let _ = preference;
        Ok(())
    }

    fn create(&self, config: &ProviderConfig) -> Result<Arc<dyn DecisionProvider>, DecisionError> {
        self.validate(config)?;
        let id = optional_option_string(&config.options, "id", "provider")?
            .unwrap_or_else(|| "deterministic".into());
        let preference = optional_string_list(&config.options, "preference", "provider")?;
        Ok(Arc::new(
            DeterministicProvider::new(id).with_preference(preference),
        ))
    }
}

/// Built-in scripted mock adapter (`kind = "mock"`), for conformance tests.
pub struct MockProviderAdapter;

impl DecisionProviderAdapter for MockProviderAdapter {
    fn kind(&self) -> &str {
        "mock"
    }

    fn description(&self) -> &str {
        "scripted mock provider for tests"
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), DecisionConfigError> {
        expect_option_keys(&config.options, &["id"], "provider")?;
        optional_option_string(&config.options, "id", "provider")?;
        Ok(())
    }

    fn create(&self, config: &ProviderConfig) -> Result<Arc<dyn DecisionProvider>, DecisionError> {
        self.validate(config)?;
        let id = optional_option_string(&config.options, "id", "provider")?
            .unwrap_or_else(|| "mock".into());
        Ok(Arc::new(MockProvider::new(id)))
    }
}

/// Parsed decision configuration. `enabled = false` is the default and is
/// exactly equivalent to an absent section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionConfig {
    /// Whether decision intelligence is enabled.
    pub enabled: bool,
    /// Provider configuration; `None` when disabled.
    pub provider: Option<ProviderConfig>,
    /// Router settings.
    pub router: ProviderRouterConfig,
    /// Journal settings.
    pub journal: JournalConfig,
    /// Contract ids allowed to trigger; empty allows every registered contract.
    pub enabled_contracts: Vec<String>,
    /// Integration mode: shadow records only; flagged permits contract-gated
    /// automatic adoption at explicitly configured call sites.
    pub mode: AdoptionMode,
}

impl Default for DecisionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: None,
            router: ProviderRouterConfig::default(),
            journal: JournalConfig::default(),
            enabled_contracts: Vec::new(),
            mode: AdoptionMode::Shadow,
        }
    }
}

impl DecisionConfig {
    /// Parse the optional `[decision]` section.
    ///
    /// Absent or `enabled = false` returns a disabled config without reading
    /// or validating provider settings. With `enabled = true`, core fields are
    /// validated here and provider options are handed to the registered
    /// adapter for validation when the runtime is built.
    pub fn from_section(section: Option<&Value>) -> Result<Self, DecisionConfigError> {
        let Some(section) = section else {
            return Ok(Self::default());
        };
        let Some(table) = section.as_object() else {
            return Err(DecisionConfigError::NotATable);
        };
        let enabled = match table.get("enabled") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(DecisionConfigError::InvalidField {
                    field: "enabled".into(),
                    reason: "must be a boolean".into(),
                });
            }
        };
        if !enabled {
            return Ok(Self::default());
        }
        for key in table.keys() {
            if !matches!(
                key.as_str(),
                "enabled" | "provider" | "router" | "journal" | "enabled_contracts" | "mode"
            ) {
                return Err(DecisionConfigError::UnknownField { field: key.clone() });
            }
        }
        let provider = table
            .get("provider")
            .ok_or_else(|| DecisionConfigError::MissingField {
                field: "provider".into(),
            })?;
        let provider = parse_provider(provider)?;
        let router = parse_router(table.get("router"))?;
        let journal = parse_journal(table.get("journal"))?;
        let enabled_contracts = match table.get("enabled_contracts") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str().map(str::to_string).ok_or_else(|| {
                        DecisionConfigError::InvalidField {
                            field: "enabled_contracts".into(),
                            reason: "every entry must be a string".into(),
                        }
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => {
                return Err(DecisionConfigError::InvalidField {
                    field: "enabled_contracts".into(),
                    reason: "must be an array of strings".into(),
                });
            }
        };
        let mode = match table.get("mode") {
            None => AdoptionMode::Shadow,
            Some(Value::String(value)) if value == "shadow" => AdoptionMode::Shadow,
            Some(Value::String(value)) if value == "flagged" => AdoptionMode::Flagged,
            Some(Value::String(other)) => {
                return Err(DecisionConfigError::InvalidField {
                    field: "mode".into(),
                    reason: format!("unknown mode `{other}` (expected shadow or flagged)"),
                });
            }
            Some(_) => {
                return Err(DecisionConfigError::InvalidField {
                    field: "mode".into(),
                    reason: "must be a string (shadow or flagged)".into(),
                });
            }
        };
        Ok(Self {
            enabled: true,
            provider: Some(provider),
            router,
            journal,
            enabled_contracts,
            mode,
        })
    }
}

fn parse_provider(value: &Value) -> Result<ProviderConfig, DecisionConfigError> {
    let Some(table) = value.as_object() else {
        return Err(DecisionConfigError::InvalidField {
            field: "provider".into(),
            reason: "must be a table".into(),
        });
    };
    let kind = match table.get("kind") {
        Some(Value::String(kind)) if !kind.trim().is_empty() => kind.clone(),
        Some(Value::String(_)) => {
            return Err(DecisionConfigError::InvalidField {
                field: "provider.kind".into(),
                reason: "must not be empty".into(),
            });
        }
        Some(_) => {
            return Err(DecisionConfigError::InvalidField {
                field: "provider.kind".into(),
                reason: "must be a string".into(),
            });
        }
        None => {
            return Err(DecisionConfigError::MissingField {
                field: "provider.kind".into(),
            });
        }
    };
    let mut options = Map::new();
    for (key, value) in table {
        if key != "kind" {
            options.insert(key.clone(), value.clone());
        }
    }
    Ok(ProviderConfig { kind, options })
}

fn parse_router(value: Option<&Value>) -> Result<ProviderRouterConfig, DecisionConfigError> {
    let Some(value) = value else {
        return Ok(ProviderRouterConfig::default());
    };
    let Some(table) = value.as_object() else {
        return Err(DecisionConfigError::InvalidField {
            field: "router".into(),
            reason: "must be a table".into(),
        });
    };
    expect_table_keys(table, &["default_deadline_ms", "max_attempts"], "router")?;
    let mut config = ProviderRouterConfig::default();
    if let Some(value) = table.get("default_deadline_ms") {
        config.default_deadline_ms =
            value.as_u64().filter(|value| *value > 0).ok_or_else(|| {
                DecisionConfigError::InvalidField {
                    field: "router.default_deadline_ms".into(),
                    reason: "must be a positive integer".into(),
                }
            })?;
    }
    if let Some(value) = table.get("max_attempts") {
        config.max_attempts = value.as_u64().map(|value| value as usize).ok_or_else(|| {
            DecisionConfigError::InvalidField {
                field: "router.max_attempts".into(),
                reason: "must be a non-negative integer".into(),
            }
        })?;
    }
    Ok(config)
}

fn parse_journal(value: Option<&Value>) -> Result<JournalConfig, DecisionConfigError> {
    let Some(value) = value else {
        return Ok(JournalConfig::default());
    };
    let Some(table) = value.as_object() else {
        return Err(DecisionConfigError::InvalidField {
            field: "journal".into(),
            reason: "must be a table".into(),
        });
    };
    expect_table_keys(
        table,
        &[
            "capacity",
            "max_age_ms",
            "include_inputs",
            "max_string_chars",
            "secrets",
        ],
        "journal",
    )?;
    let mut config = JournalConfig::default();
    if let Some(value) = table.get("capacity") {
        config.capacity = value
            .as_u64()
            .filter(|value| *value > 0)
            .map(|value| value as usize)
            .ok_or_else(|| DecisionConfigError::InvalidField {
                field: "journal.capacity".into(),
                reason: "must be a positive integer".into(),
            })?;
    }
    if let Some(value) = table.get("max_age_ms") {
        config.max_age_ms = value.as_u64().filter(|value| *value > 0).ok_or_else(|| {
            DecisionConfigError::InvalidField {
                field: "journal.max_age_ms".into(),
                reason: "must be a positive integer".into(),
            }
        })?;
    }
    if let Some(value) = table.get("include_inputs") {
        config.include_inputs =
            value
                .as_bool()
                .ok_or_else(|| DecisionConfigError::InvalidField {
                    field: "journal.include_inputs".into(),
                    reason: "must be a boolean".into(),
                })?;
    }
    if let Some(value) = table.get("max_string_chars") {
        config.max_string_chars = value
            .as_u64()
            .filter(|value| *value > 0)
            .map(|value| value as usize)
            .ok_or_else(|| DecisionConfigError::InvalidField {
                field: "journal.max_string_chars".into(),
                reason: "must be a positive integer".into(),
            })?;
    }
    if let Some(value) = table.get("secrets") {
        config.secrets = value
            .as_array()
            .ok_or_else(|| DecisionConfigError::InvalidField {
                field: "journal.secrets".into(),
                reason: "must be an array of strings".into(),
            })?
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| DecisionConfigError::InvalidField {
                        field: "journal.secrets".into(),
                        reason: "every entry must be a string".into(),
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
    }
    Ok(config)
}

pub(crate) fn expect_table_keys(
    table: &Map<String, Value>,
    allowed: &[&str],
    prefix: &str,
) -> Result<(), DecisionConfigError> {
    for key in table.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(DecisionConfigError::UnknownField {
                field: format!("{prefix}.{key}"),
            });
        }
    }
    Ok(())
}

pub(crate) fn expect_option_keys(
    options: &Map<String, Value>,
    allowed: &[&str],
    prefix: &str,
) -> Result<(), DecisionConfigError> {
    expect_table_keys(options, allowed, prefix)
}

pub(crate) fn required_option_string(
    options: &Map<String, Value>,
    key: &str,
    prefix: &str,
) -> Result<String, DecisionConfigError> {
    let value = optional_option_string(options, key, prefix)?.ok_or_else(|| {
        DecisionConfigError::MissingField {
            field: format!("{prefix}.{key}"),
        }
    })?;
    if value.trim().is_empty() {
        return Err(DecisionConfigError::InvalidField {
            field: format!("{prefix}.{key}"),
            reason: "must not be empty".into(),
        });
    }
    Ok(value)
}

pub(crate) fn optional_option_string(
    options: &Map<String, Value>,
    key: &str,
    prefix: &str,
) -> Result<Option<String>, DecisionConfigError> {
    match options.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(DecisionConfigError::InvalidField {
            field: format!("{prefix}.{key}"),
            reason: "must be a string".into(),
        }),
    }
}

pub(crate) fn optional_string_list(
    options: &Map<String, Value>,
    key: &str,
    prefix: &str,
) -> Result<Vec<String>, DecisionConfigError> {
    match options.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| DecisionConfigError::InvalidField {
                        field: format!("{prefix}.{key}"),
                        reason: "every entry must be a string".into(),
                    })
            })
            .collect(),
        Some(_) => Err(DecisionConfigError::InvalidField {
            field: format!("{prefix}.{key}"),
            reason: "must be an array of strings".into(),
        }),
    }
}

pub(crate) fn resolve_option_api_key(
    options: &Map<String, Value>,
    prefix: &str,
) -> Result<Option<String>, DecisionConfigError> {
    let api_key = optional_option_string(options, "api_key", prefix)?;
    let api_key_env = optional_option_string(options, "api_key_env", prefix)?;
    if api_key.is_some() && api_key_env.is_some() {
        return Err(DecisionConfigError::InvalidField {
            field: format!("{prefix}.api_key"),
            reason: "specify only one of api_key or api_key_env".into(),
        });
    }
    if let Some(env_name) = api_key_env {
        let value = std::env::var(&env_name).map_err(|_| DecisionConfigError::InvalidField {
            field: format!("{prefix}.api_key_env"),
            reason: format!("environment variable `{env_name}` is not set"),
        })?;
        if value.trim().is_empty() {
            return Err(DecisionConfigError::InvalidField {
                field: format!("{prefix}.api_key_env"),
                reason: format!("environment variable `{env_name}` is empty"),
            });
        }
        return Ok(Some(value));
    }
    Ok(api_key)
}

pub(crate) fn optional_positive_u64(
    options: &Map<String, Value>,
    key: &str,
    prefix: &str,
) -> Result<Option<u64>, DecisionConfigError> {
    match options.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|value| *value > 0)
            .map(Some)
            .ok_or_else(|| DecisionConfigError::InvalidField {
                field: format!("{prefix}.{key}"),
                reason: "must be a positive integer".into(),
            }),
    }
}
