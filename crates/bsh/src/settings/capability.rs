//! Host bridge to the provider-independent model capability contract.
//!
//! Model management asks the capability adapters which models a provider
//! serves and which context window it advertises, instead of reading the
//! OpenAI-style `/models` body itself. Discovered facts keep their provenance,
//! and a model whose provider declared nothing stays absent: nothing here
//! invents a default length.

use std::collections::BTreeMap;

use react::llm::capability::{
    CapabilityDiscoveryRequest, CapabilityDiscoveryResult, CapabilityService, ProviderType,
    default_cache_path,
};

use super::global::Provider;

/// A list-models discovery request for one host provider. The adapter family
/// is inferred from the provider; no context limit is supplied here.
pub(crate) fn list_request(
    provider_id: &str,
    provider: &Provider,
    api_key: Option<String>,
    refresh: bool,
) -> CapabilityDiscoveryRequest {
    let kind = ProviderType::infer(
        provider_id,
        &provider.base_url,
        provider.api_mode.as_deref(),
    );
    CapabilityDiscoveryRequest::list(provider_id, kind, provider.base_url.trim())
        .with_api_key(api_key)
        .with_refresh(refresh)
}

/// The discovery service backed by the host's persisted capability cache.
pub(crate) fn service() -> CapabilityService {
    CapabilityService::new().with_persistent_cache(default_cache_path(&super::dir()))
}

/// The context windows a model list declares, keyed by model id. A model whose
/// provider declared nothing is absent from the map rather than guessed.
pub(crate) fn declared_windows(result: &CapabilityDiscoveryResult) -> BTreeMap<String, u32> {
    result
        .models
        .iter()
        .filter_map(|model| {
            model
                .context_window_u32()
                .map(|window| (model.model_id.clone(), window))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use react::llm::capability::{
        CAP_CONTEXT_TOTAL, CapabilityEvidence, CapabilityOverrides, CapabilityScope,
        CapabilitySource, EvidenceConfidence, ModelCapabilities, resolve_capabilities,
    };

    fn provider(base_url: &str) -> Provider {
        Provider {
            base_url: base_url.to_string(),
            ..Provider::default()
        }
    }

    fn advertised(tokens: u64) -> ModelCapabilities {
        let evidence = vec![CapabilityEvidence {
            capability: CAP_CONTEXT_TOTAL.to_string(),
            value: serde_json::json!(tokens),
            source: CapabilitySource::new("nvidia_nim.models", "NVIDIA NIM model list"),
            scope: CapabilityScope::Model,
            confidence: EvidenceConfidence::Advertised,
            ..CapabilityEvidence::default()
        }];
        resolve_capabilities(
            "glm-5.3-flash",
            "nvidia",
            &evidence,
            &CapabilityOverrides::default(),
        )
    }

    #[test]
    fn the_request_picks_the_adapter_from_the_provider() {
        let nvidia = list_request(
            "nvidia",
            &provider("https://integrate.api.nvidia.com/v1"),
            Some("key".to_string()),
            true,
        );
        assert_eq!(nvidia.provider_type, ProviderType::NvidiaNim);
        assert_eq!(nvidia.endpoint, "https://integrate.api.nvidia.com/v1");
        assert!(nvidia.refresh);

        let ollama = list_request("local", &provider("http://127.0.0.1:11434"), None, false);
        assert_eq!(ollama.provider_type, ProviderType::Ollama);
    }

    #[test]
    fn a_model_with_no_declared_window_is_absent_from_the_map() {
        let quiet = ModelCapabilities::unknown("local-llm", "local");
        let result = CapabilityDiscoveryResult {
            models: vec![advertised(131_072), quiet],
            ..CapabilityDiscoveryResult::default()
        };
        let windows = declared_windows(&result);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows.get("glm-5.3-flash"), Some(&131_072));
        assert!(!windows.contains_key("local-llm"));
    }
}
