//! Discovery service: registry + cache + failure handling.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;

use super::cache::{CapabilityCache, CapabilityCacheConfig};
use super::provider::{
    CapabilityDiscoveryRequest, CapabilityDiscoveryResult, CapabilityError,
    CapabilityProviderRegistry, DiscoveryHttp, ReqwestDiscoveryHttp,
};
use super::types::ProviderType;

/// Bounded discovery entry point used by providers and the host.
pub struct CapabilityService {
    registry: Arc<CapabilityProviderRegistry>,
    cache: Arc<CapabilityCache>,
}

impl CapabilityService {
    /// Build a service with the default HTTP transport and memory cache.
    pub fn new() -> Self {
        let http: Arc<dyn DiscoveryHttp> = Arc::new(ReqwestDiscoveryHttp::new());
        let registry = Arc::new(CapabilityProviderRegistry::with_defaults(http));
        Self {
            registry,
            cache: Arc::new(CapabilityCache::default()),
        }
    }

    /// Build a service with a custom transport (used by fixture tests).
    pub fn with_http(http: Arc<dyn DiscoveryHttp>) -> Self {
        let registry = Arc::new(CapabilityProviderRegistry::with_defaults(http));
        Self {
            registry,
            cache: Arc::new(CapabilityCache::default()),
        }
    }

    /// Build a service with a custom cache.
    pub fn with_cache(http: Arc<dyn DiscoveryHttp>, cache: Arc<CapabilityCache>) -> Self {
        let registry = Arc::new(CapabilityProviderRegistry::with_defaults(http));
        Self { registry, cache }
    }

    /// Build a service from an existing registry and cache.
    pub fn from_parts(
        registry: Arc<CapabilityProviderRegistry>,
        cache: Arc<CapabilityCache>,
    ) -> Self {
        Self { registry, cache }
    }

    /// Use the persistent cache at `path`.
    pub fn with_persistent_cache(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.cache = Arc::new(CapabilityCache::persistent(
            path,
            CapabilityCacheConfig::default(),
        ));
        self
    }

    /// The cache in use.
    pub fn cache(&self) -> &CapabilityCache {
        &self.cache
    }

    /// The adapter registry in use.
    pub fn registry(&self) -> &CapabilityProviderRegistry {
        &self.registry
    }

    /// Discover one provider or model, using fresh cache entries when valid and
    /// returning last-known-good stale entries when the provider call fails.
    pub async fn discover(
        &self,
        request: CapabilityDiscoveryRequest,
    ) -> Result<CapabilityDiscoveryResult, CapabilityError> {
        if request.provider_type != ProviderType::Gguf && request.endpoint.trim().is_empty() {
            return Err(CapabilityError::Other(
                "provider endpoint is empty".to_string(),
            ));
        }
        if !(Duration::from_secs(1)..=Duration::from_secs(120)).contains(&request.timeout) {
            return Err(CapabilityError::Other(
                "discovery timeout must be between 1 and 120 seconds".to_string(),
            ));
        }
        let key = cache_key(&request);
        let now = Utc::now();
        if !request.refresh
            && let Some(found) =
                self.cache
                    .lookup(&key, request.deployment_fingerprint.as_deref(), now)
            && found.fresh
        {
            return Ok(found.result);
        }
        let provider = self.registry.provider(request.provider_type);
        match provider.discover(&request).await {
            Ok(mut result) => {
                // A successful live call is never marked stale or cached-flag.
                result.from_cache = false;
                result.stale = false;
                self.cache.insert(
                    key,
                    result.clone(),
                    request.deployment_fingerprint.clone(),
                    now,
                );
                Ok(result)
            }
            Err(error) => {
                if let Some(mut stale) = self.cache.lookup_last_known_good(
                    &key,
                    request.deployment_fingerprint.as_deref(),
                    now,
                ) {
                    stale.result.partial = true;
                    stale.result.warnings.push(format!(
                        "provider discovery failed; returned stale cached capabilities: {error}"
                    ));
                    return Ok(stale.result);
                }
                Err(error)
            }
        }
    }

    /// Remove a cached entry.
    pub fn invalidate(&self, request: &CapabilityDiscoveryRequest) {
        self.cache.invalidate(&cache_key(request));
    }

    /// Prune entries older than the stale budget.
    pub fn prune(&self) {
        self.cache.prune(Utc::now());
    }
}

impl Default for CapabilityService {
    fn default() -> Self {
        Self::new()
    }
}

fn cache_key(request: &CapabilityDiscoveryRequest) -> String {
    format!(
        "{}|{}|{}|{}",
        request.provider_type.as_str(),
        request.provider_id,
        request.endpoint.trim_end_matches('/'),
        request.model_id.as_deref().unwrap_or("*")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::capability::types::DiscoveryLevel;
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Clone)]
    struct FlakyHttp {
        ok: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl DiscoveryHttp for FlakyHttp {
        async fn request(
            &self,
            _method: &str,
            _url: &str,
            _headers: &[(String, String)],
            _body: Option<&Value>,
            _timeout: Duration,
        ) -> Result<super::super::provider::HttpResponse, CapabilityError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.ok.load(Ordering::SeqCst) {
                return Err(CapabilityError::Http("offline".to_string()));
            }
            Ok(super::super::provider::HttpResponse {
                status: 200,
                body: json!({"data": [{"id": "model-a", "context_length": 32768}]}),
            })
        }
    }

    fn request() -> CapabilityDiscoveryRequest {
        CapabilityDiscoveryRequest::list(
            "custom",
            ProviderType::OpenAiCompatible,
            "https://api.example/v1",
        )
        .with_level(DiscoveryLevel::Basic)
    }

    #[tokio::test]
    async fn fresh_results_are_served_from_cache_and_refresh_bypasses_it() {
        let ok = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let http = Arc::new(FlakyHttp {
            ok: ok.clone(),
            calls: calls.clone(),
        });
        let service = CapabilityService::with_http(http);
        let first = service.discover(request()).await.unwrap();
        assert!(!first.from_cache);
        let second = service.discover(request()).await.unwrap();
        assert!(second.from_cache);
        assert!(!second.stale);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let refreshed = service
            .discover(request().with_refresh(true))
            .await
            .unwrap();
        assert!(!refreshed.from_cache);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stale_while_error_returns_last_known_good_with_warning() {
        let ok = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let http = Arc::new(FlakyHttp {
            ok: ok.clone(),
            calls: calls.clone(),
        });
        // A short model TTL makes the entry stale immediately after insertion.
        let cache = Arc::new(CapabilityCache::new(CapabilityCacheConfig {
            model_ttl: Duration::ZERO,
            stale_budget: Duration::from_secs(60),
            ..Default::default()
        }));
        let service = CapabilityService::with_cache(http, cache);
        let first = service.discover(request()).await.unwrap();
        assert_eq!(first.models[0].context.effective_total_max, Some(32_768));

        ok.store(false, Ordering::SeqCst);
        let stale = service
            .discover(request().with_refresh(true))
            .await
            .unwrap();
        assert!(stale.stale);
        assert!(stale.partial);
        assert!(stale.from_cache);
        assert!(
            stale
                .warnings
                .iter()
                .any(|warning| warning.contains("stale cached capabilities"))
        );
        assert_eq!(stale.models[0].context.effective_total_max, Some(32_768));
    }

    #[tokio::test]
    async fn no_cache_and_error_is_a_typed_error() {
        let http = Arc::new(FlakyHttp {
            ok: Arc::new(AtomicBool::new(false)),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let service = CapabilityService::with_http(http);
        let error = service.discover(request()).await.unwrap_err();
        assert!(matches!(error, CapabilityError::Http(_)));
    }

    #[tokio::test]
    async fn empty_endpoint_and_bad_timeout_are_rejected() {
        let service = CapabilityService::new();
        let mut bad = request();
        bad.endpoint.clear();
        assert!(service.discover(bad).await.is_err());
        let mut timeout = request();
        timeout.timeout = Duration::from_millis(5);
        assert!(service.discover(timeout).await.is_err());
    }
}
