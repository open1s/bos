//! Builds the optional Decision Intelligence runtime from BSH settings.

use serde_json::{Map, Value, json};

use super::global::DecisionSection;

/// Convert BSH `[decision]` settings into the runtime configuration JSON.
///
/// The BSH settings file is the source of truth for the provider; the
/// credential is resolved from the vault entry named by `api_key_vault`,
/// then the legacy inline `api_key`, then `api_key_env` (resolved by the
/// adapter from the environment).
pub(crate) fn section_json(
    section: &DecisionSection,
    vault: Option<&crate::vault::Vault>,
) -> Value {
    let mut provider = Map::new();
    provider.insert(
        "kind".to_string(),
        Value::String(section.provider_kind.trim().to_lowercase()),
    );
    for (key, value) in &section.options {
        if key != "kind" {
            provider.insert(key.clone(), value.clone());
        }
    }
    if !section.provider_id.trim().is_empty() {
        provider.insert(
            "id".to_string(),
            Value::String(section.provider_id.trim().to_string()),
        );
    }
    let kind = section.provider_kind.trim().to_lowercase();
    let network_kind = !matches!(kind.as_str(), "deterministic" | "mock");
    if !section.preference.is_empty() {
        provider.insert(
            "preference".to_string(),
            Value::Array(
                section
                    .preference
                    .iter()
                    .map(|item| Value::String(item.clone()))
                    .collect(),
            ),
        );
    }
    if network_kind {
        let url = section.url.trim();
        if !url.is_empty() {
            let key = if kind == "jev" { "endpoint" } else { "url" };
            provider.insert(key.to_string(), Value::String(url.to_string()));
        }
        if !section.model_id.trim().is_empty() {
            provider.insert(
                "model_id".to_string(),
                Value::String(section.model_id.trim().to_string()),
            );
        }
        if !section.model_version.trim().is_empty() {
            provider.insert(
                "model_version".to_string(),
                Value::String(section.model_version.trim().to_string()),
            );
        }
        if section.timeout_ms > 0 {
            provider.insert(
                "timeout_ms".to_string(),
                Value::Number(section.timeout_ms.into()),
            );
        }
        let vault_key = vault
            .filter(|_| !section.vault_entry().is_empty())
            .and_then(|vault| vault.resolve(section.vault_entry()))
            .map(|secret| secret.as_str().to_string());
        let inline_key = section
            .legacy_api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_string);
        if let Some(api_key) = vault_key.or(inline_key) {
            provider.insert("api_key".to_string(), Value::String(api_key));
        } else if !section.api_key_env.trim().is_empty() {
            provider.insert(
                "api_key_env".to_string(),
                Value::String(section.api_key_env.trim().to_string()),
            );
        }
    }
    json!({
        "enabled": section.enabled,
        "mode": section.mode.trim().to_lowercase(),
        "provider": Value::Object(provider),
        "enabled_contracts": section.enabled_contracts,
        "journal": {
            "capacity": section.journal.capacity,
            "max_age_ms": section.journal.max_age_ms,
            "include_inputs": section.journal.include_inputs,
            "max_string_chars": section.journal.max_string_chars,
        },
        "router": {
            "default_deadline_ms": section.router.default_deadline_ms,
            "max_attempts": section.router.max_attempts,
        }
    })
}

/// Build the optional runtime from BSH settings.
///
/// Disabled settings return `Disabled` without constructing or validating any
/// provider. Enabled but invalid settings return a diagnostic config error.
pub(crate) fn runtime_from_section(
    section: &DecisionSection,
    vault: Option<&crate::vault::Vault>,
) -> Result<react::decision::DecisionRuntimeState, String> {
    if !section.enabled {
        return Ok(react::decision::DecisionRuntimeState::Disabled);
    }
    let config = section_json(section, vault);
    let registry = agent::agent::config::default_decision_registry();
    react::decision::DecisionRuntime::from_config_with_registry(Some(&config), &registry)
        .map_err(|error| format!("invalid [decision] settings: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opt-in smoke test against the user's configured provider and vault.
    #[tokio::test]
    #[ignore = "calls the configured external model"]
    async fn live_configured_decision_smoke() {
        use react::decision::{
            AdoptionMode, DecisionCandidate, DecisionEngine, DecisionRequest, DecisionType,
            contract_ref,
        };
        let settings = crate::settings::global::GlobalSettings::load(
            &crate::settings::global::GlobalSettings::path(),
        ).expect("load global settings");
        let vault = crate::vault::Vault::new(crate::settings::dir().join(".vault.bin"));
        let state = runtime_from_section(&settings.decision, Some(&vault))
            .expect("construct configured runtime");
        let runtime = state.runtime().expect("decision runtime enabled");
        let mut passed = true;
        for (contract, kind, input) in [
            ("tool.ranking", DecisionType::Choice, json!({"task": "Read a local text file"})),
            ("delegation.target", DecisionType::Choice, json!({"task": "Read a local text file"})),
        ] {
            let request = DecisionRequest::choice(
                contract_ref(contract, "1.0.0").expect("contract"),
                kind,
                input,
                vec![
                    DecisionCandidate::new("read", "Read a local text file"),
                    DecisionCandidate::new("write", "Write a local text file"),
                ],
            );
            let run = runtime.decide(request, AdoptionMode::Shadow).await;
            eprintln!("{contract}: outcome={} disposition={:?} reasons={:?}",
                run.outcome, run.disposition, run.evaluation.reason_codes);
            passed &= run.outcome == react::decision::DecisionOutcome::Recommended;
        }
        if let Some(key) = vault.resolve(settings.decision.vault_entry()) {
            let url = format!("{}/chat/completions", settings.decision.url.trim_end_matches('/'));
            let response = reqwest::Client::new().post(url)
                .bearer_auth(key.as_str())
                .timeout(std::time::Duration::from_secs(10))
                .json(&json!({"model": settings.decision.model_id, "messages": [{"role": "user", "content": "Return a short greeting."}]}))
                .send().await;
            eprintln!("configured chat route HTTP status={:?}", response.map(|r| r.status().as_u16()).ok());
        } else {
            eprintln!("configured vault entry is unavailable");
        }
        let mut alternate = settings.decision.clone();
        alternate.provider_kind = "nemotron".into();
        let alternate = runtime_from_section(&alternate, Some(&vault)).expect("SystemOne configuration");
        let alternate = alternate.runtime().expect("SystemOne enabled");
        let request = DecisionRequest::choice(
            contract_ref("action.safety", "1.0.0").expect("contract"),
            DecisionType::Binary,
            json!({"state": "Task: read a local file\nProposed tool action: read_file {}"}),
            vec![DecisionCandidate::new("action", "Read a local file")],
        );
        let run = alternate.decide(request, AdoptionMode::Shadow).await;
        eprintln!("SystemOne binary: outcome={} reasons={:?}", run.outcome, run.evaluation.reason_codes);
        if let Some(base) = settings.decision.url.strip_suffix("/systemone") {
            let mut chat = settings.decision.clone();
            chat.url = base.to_string();
            let chat = runtime_from_section(&chat, Some(&vault)).expect("chat configuration");
            let chat = chat.runtime().expect("chat enabled");
            let request = DecisionRequest::choice(
                contract_ref("tool.ranking", "1.0.0").expect("contract"),
                DecisionType::Choice,
                json!({"task": "Read a local text file"}),
                vec![DecisionCandidate::new("read", "Read a file"), DecisionCandidate::new("write", "Write a file")],
            );
            let run = chat.decide(request, AdoptionMode::Shadow).await;
            eprintln!("standard chat route: outcome={} reasons={:?}", run.outcome, run.evaluation.reason_codes);
        }
        assert!(passed, "configured LLM provider did not return valid recommendations");
    }
    use crate::settings::global::{DecisionJournalSection, DecisionRouterSection, DecisionSection};

    #[test]
    fn disabled_section_produces_no_runtime_and_no_provider_work() {
        let section = DecisionSection::default();
        assert!(!section.enabled);
        let state = runtime_from_section(&section, None).expect("disabled");
        assert!(!state.is_enabled());
    }

    #[test]
    fn enabled_http_section_builds_runtime_with_vault_or_inline_key() {
        let section = DecisionSection {
            enabled: true,
            provider_kind: "http".into(),
            url: "http://127.0.0.1:8080/decision".into(),
            legacy_api_key: Some("sk-inline".into()),
            model_id: "decision-model".into(),
            timeout_ms: 1500,
            enabled_contracts: vec!["tool.ranking".into()],
            ..DecisionSection::default()
        };
        let json = section_json(&section, None);
        assert_eq!(json["provider"]["kind"], "http");
        assert_eq!(json["provider"]["url"], "http://127.0.0.1:8080/decision");
        assert_eq!(json["provider"]["api_key"], "sk-inline");
        assert_eq!(json["provider"]["timeout_ms"], 1500);
        let state = runtime_from_section(&section, None).expect("runtime");
        assert!(state.is_enabled());

        let missing_url = DecisionSection {
            url: String::new(),
            ..section
        };
        let error = runtime_from_section(&missing_url, None).expect_err("url required");
        assert!(error.contains("provider.url"), "{error}");
    }

    #[test]
    fn deterministic_section_maps_preference_and_jev_maps_endpoint() {
        let deterministic = DecisionSection {
            enabled: true,
            provider_kind: "deterministic".into(),
            preference: vec!["read_file".into(), "bash".into()],
            ..DecisionSection::default()
        };
        let json = section_json(&deterministic, None);
        assert_eq!(json["provider"]["kind"], "deterministic");
        assert_eq!(json["provider"]["preference"][0], "read_file");
        assert!(runtime_from_section(&deterministic, None).is_ok());

        let jev = DecisionSection {
            enabled: true,
            provider_kind: "jev".into(),
            url: "http://127.0.0.1:8080/decision".into(),
            model_id: "jev-decider".into(),
            ..DecisionSection::default()
        };
        let json = section_json(&jev, None);
        assert_eq!(
            json["provider"]["endpoint"],
            "http://127.0.0.1:8080/decision"
        );
        assert!(runtime_from_section(&jev, None).is_ok());

        let journal = DecisionJournalSection::default();
        assert_eq!(journal.capacity, 512);
        let router = DecisionRouterSection::default();
        assert_eq!(router.max_attempts, 1);
    }
    #[test]
    fn bsh_settings_example_parses_and_keys_are_not_written_back() {
        let example = include_str!("../../../../docs/decision-provider-example.toml");
        let settings =
            crate::settings::global::GlobalSettings::from_toml(example).expect("example parses");
        assert!(settings.decision.enabled);
        assert_eq!(settings.decision.provider_kind, "http");
        assert_eq!(settings.decision.url, "http://127.0.0.1:8080/decision");
        assert_eq!(
            settings.decision.legacy_api_key.as_deref(),
            Some("sk-your-decision-model-key")
        );
        assert_eq!(settings.decision.vault_entry(), "decision:api_key");
        let written = settings.to_toml().expect("serialize");
        assert!(
            !written.contains("sk-your-decision-model-key"),
            "inline API key is never written back"
        );
        assert!(!written.contains("api_key = "));
        let reparsed =
            crate::settings::global::GlobalSettings::from_toml(&written).expect("reparse");
        assert_eq!(reparsed.decision.mode, "shadow");
        assert_eq!(reparsed.decision.journal.capacity, 512);
        assert_eq!(reparsed.decision.router.max_attempts, 1);

        let disabled = crate::settings::global::GlobalSettings::from_toml(
            "[decision]\nenabled = false\nprovider_kind = \"unknown\"\n",
        )
        .expect("disabled section parses even with unknown provider kind");
        assert!(!disabled.decision.enabled);
    }
    #[test]
    fn nemotron_settings_map_to_systemone_provider_options() {
        let mut options = std::collections::BTreeMap::new();
        options.insert("question_id".to_string(), serde_json::json!("safe_to_run"));
        let section = DecisionSection {
            enabled: true,
            provider_kind: "nemotron".into(),
            url: "https://integrate.api.nvidia.com/v1/systemone".into(),
            legacy_api_key: Some("nvapi-test".into()),
            model_id: "nvidia/nemotron-3.5-decision-8b".into(),
            timeout_ms: 60_000,
            enabled_contracts: vec!["action.safety".into()],
            options,
            ..DecisionSection::default()
        };
        let json = section_json(&section, None);
        assert_eq!(json["provider"]["kind"], "nemotron");
        assert_eq!(
            json["provider"]["url"],
            "https://integrate.api.nvidia.com/v1/systemone"
        );
        assert_eq!(
            json["provider"]["model_id"],
            "nvidia/nemotron-3.5-decision-8b"
        );
        assert_eq!(json["provider"]["question_id"], "safe_to_run");
        assert_eq!(json["provider"]["api_key"], "nvapi-test");
        let state = runtime_from_section(&section, None).expect("nemotron runtime");
        assert!(state.is_enabled());
    }
}
