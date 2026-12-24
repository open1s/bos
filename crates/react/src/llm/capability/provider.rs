//! Provider-neutral discovery contract and provider adapters.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::gguf;
use super::resolver::{
    CAP_CONTEXT_INPUT, CAP_CONTEXT_TOTAL, CAP_GENERATION_OUTPUT, resolve_capabilities,
};
use super::types::{
    CapabilityEvidence, CapabilityScope, CapabilitySource, EvidenceConfidence, ModelCapabilities,
    ProviderType,
};

/// Default bound for one discovery request.
pub const DEFAULT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);

/// A non-success outcome from a discovery adapter.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CapabilityError {
    /// The provider/endpoint does not support this discovery probe.
    #[error("capability discovery is unsupported: {0}")]
    Unsupported(String),
    /// The provider rejected the credential.
    #[error("capability discovery was unauthorized")]
    Unauthorized,
    /// The model or endpoint was not found.
    #[error("capability discovery endpoint or model not found")]
    NotFound,
    /// The probe timed out.
    #[error("capability discovery timed out")]
    Timeout,
    /// A provider returned an HTTP error.
    #[error("capability discovery HTTP error: {0}")]
    Http(String),
    /// A response could not be parsed.
    #[error("capability discovery parse error: {0}")]
    Parse(String),
    /// Any other discovery failure.
    #[error("capability discovery failed: {0}")]
    Other(String),
}

impl CapabilityError {
    /// Whether an optional probe can be treated as absent.
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Unsupported(_) | Self::NotFound)
    }
}

/// One bounded HTTP exchange used by adapters.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Decoded JSON body, or a string value when the body was not JSON.
    pub body: Value,
}

/// HTTP abstraction so adapter contracts are fixture-testable without a server.
#[async_trait]
pub trait DiscoveryHttp: Send + Sync {
    /// Send one request with a bounded timeout.
    async fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<HttpResponse, CapabilityError>;
}

/// Reqwest-backed transport for real provider discovery.
#[derive(Clone)]
pub struct ReqwestDiscoveryHttp {
    client: Client,
}

impl ReqwestDiscoveryHttp {
    /// Build the shared bounded client.
    pub fn new() -> Self {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("failed to build capability discovery HTTP client");
        Self { client }
    }
}

impl Default for ReqwestDiscoveryHttp {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl DiscoveryHttp for ReqwestDiscoveryHttp {
    async fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<HttpResponse, CapabilityError> {
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|error| CapabilityError::Other(error.to_string()))?;
        let mut builder = self.client.request(method, url).timeout(timeout);
        for (name, value) in headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let response = builder.send().await.map_err(|error| {
            if error.is_timeout() {
                CapabilityError::Timeout
            } else {
                CapabilityError::Http(error.to_string())
            }
        })?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|error| CapabilityError::Http(error.to_string()))?;
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok(HttpResponse { status, body })
    }
}

/// What one discovery call asks for.
#[derive(Debug, Clone)]
pub struct CapabilityDiscoveryRequest {
    /// Provider identifier.
    pub provider_id: String,
    /// Adapter family.
    pub provider_type: ProviderType,
    /// Base endpoint, for example `https://host/v1`.
    pub endpoint: String,
    /// Credential, when the provider needs one. Never logged.
    pub api_key: Option<String>,
    /// One model to inspect; `None` asks for the model list.
    pub model_id: Option<String>,
    /// How much discovery effort to spend.
    pub level: super::types::DiscoveryLevel,
    /// Bypass fresh cache entries.
    pub refresh: bool,
    /// Deployment fingerprint used to invalidate runtime facts.
    pub deployment_fingerprint: Option<String>,
    /// Per-call timeout.
    pub timeout: Duration,
}

impl CapabilityDiscoveryRequest {
    /// Build a list-models request.
    pub fn list(
        provider_id: impl Into<String>,
        provider_type: ProviderType,
        endpoint: impl Into<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            provider_type,
            endpoint: endpoint.into(),
            api_key: None,
            model_id: None,
            level: super::types::DiscoveryLevel::Standard,
            refresh: false,
            deployment_fingerprint: None,
            timeout: DEFAULT_DISCOVERY_TIMEOUT,
        }
    }

    /// Build a single-model request.
    pub fn model(
        provider_id: impl Into<String>,
        provider_type: ProviderType,
        endpoint: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        let mut request = Self::list(provider_id, provider_type, endpoint);
        request.model_id = Some(model_id.into());
        request
    }

    /// Attach a credential.
    pub fn with_api_key(mut self, api_key: Option<String>) -> Self {
        self.api_key = api_key.filter(|key| !key.trim().is_empty());
        self
    }

    /// Set the discovery level.
    pub fn with_level(mut self, level: super::types::DiscoveryLevel) -> Self {
        self.level = level;
        self
    }

    /// Mark this call as an explicit refresh.
    pub fn with_refresh(mut self, refresh: bool) -> Self {
        self.refresh = refresh;
        self
    }

    /// Attach a deployment fingerprint.
    pub fn with_deployment_fingerprint(mut self, fingerprint: Option<String>) -> Self {
        self.deployment_fingerprint = fingerprint;
        self
    }

    /// Set the request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// Result of one discovery call. Partial results carry warnings instead of
/// inventing values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CapabilityDiscoveryResult {
    /// Models discovered, each with its evidence and resolved view.
    pub models: Vec<ModelCapabilities>,
    /// Non-fatal warnings from unsupported or failed optional probes.
    pub warnings: Vec<String>,
    /// Whether at least one requested probe was unsupported or failed while
    /// other facts were still collected.
    pub partial: bool,
    /// Whether the result came from the cache.
    pub from_cache: bool,
    /// Whether cached evidence was stale and returned as last-known-good.
    pub stale: bool,
}

/// Provider adapter contract. Adapters return evidence, not final policy.
#[async_trait]
pub trait CapabilityProvider: Send + Sync {
    /// The provider family this adapter serves.
    fn provider_type(&self) -> ProviderType;

    /// Discover model identity and capabilities.
    async fn discover(
        &self,
        request: &CapabilityDiscoveryRequest,
    ) -> Result<CapabilityDiscoveryResult, CapabilityError>;
}

/// Registry mapping provider families to adapters.
pub struct CapabilityProviderRegistry {
    providers: HashMap<ProviderType, Arc<dyn CapabilityProvider>>,
    fallback: Arc<dyn CapabilityProvider>,
    http: Arc<dyn DiscoveryHttp>,
}

impl CapabilityProviderRegistry {
    /// Build the default registry with every built-in adapter.
    pub fn with_defaults(http: Arc<dyn DiscoveryHttp>) -> Self {
        let openai: Arc<dyn CapabilityProvider> = Arc::new(OpenAiCompatibleProvider::new(
            ProviderType::OpenAiCompatible,
            Arc::clone(&http),
        ));
        let mut registry = Self {
            providers: HashMap::new(),
            fallback: Arc::clone(&openai),
            http: Arc::clone(&http),
        };
        for kind in [
            ProviderType::OpenAi,
            ProviderType::OpenAiCompatible,
            ProviderType::OpenRouter,
            ProviderType::OmLx,
            ProviderType::Vllm,
            ProviderType::Sglang,
        ] {
            registry.register(Arc::new(OpenAiCompatibleProvider::new(
                kind,
                Arc::clone(&http),
            )));
        }
        registry.register(Arc::new(NvidiaNimProvider::new(Arc::clone(&http))));
        registry.register(Arc::new(AnthropicProvider::new(Arc::clone(&http))));
        registry.register(Arc::new(OllamaProvider::new(Arc::clone(&http))));
        registry.register(Arc::new(HuggingFaceProvider::new(Arc::clone(&http))));
        registry.register(Arc::new(GgufProvider));
        registry
    }

    /// Register one adapter, replacing any previous adapter for its type.
    pub fn register(&mut self, provider: Arc<dyn CapabilityProvider>) {
        self.providers.insert(provider.provider_type(), provider);
    }

    /// The transport adapters share.
    pub fn http(&self) -> Arc<dyn DiscoveryHttp> {
        Arc::clone(&self.http)
    }

    /// Find the adapter for a provider type.
    pub fn provider(&self, kind: ProviderType) -> Arc<dyn CapabilityProvider> {
        self.providers
            .get(&kind)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&self.fallback))
    }
}

/// The OpenAI-compatible adapter. It reads only explicitly present fields and
/// treats prompt-only limits separately from total sequence limits.
pub struct OpenAiCompatibleProvider {
    kind: ProviderType,
    http: Arc<dyn DiscoveryHttp>,
}

impl OpenAiCompatibleProvider {
    /// Build an adapter for one OpenAI-compatible provider family.
    pub fn new(kind: ProviderType, http: Arc<dyn DiscoveryHttp>) -> Self {
        Self { kind, http }
    }
}

#[async_trait]
impl CapabilityProvider for OpenAiCompatibleProvider {
    fn provider_type(&self) -> ProviderType {
        self.kind
    }

    async fn discover(
        &self,
        request: &CapabilityDiscoveryRequest,
    ) -> Result<CapabilityDiscoveryResult, CapabilityError> {
        let head = Headers::for_request(request);
        let url = openai_models_url(&request.endpoint);
        let body = execute_get(&*self.http, &url, &head.values, request.timeout).await?;
        let mut models =
            parse_models_list(&body, self.kind, &request.provider_id, &url, Utc::now())?;
        if let Some(wanted) = request.model_id.as_deref() {
            models.retain(|model| {
                model.model_id == wanted || model.model_id == strip_provider(wanted)
            });
            if models.is_empty() {
                models.push(ModelCapabilities::unknown(wanted, &request.provider_id));
            }
        }
        let mut warnings = Vec::new();
        let mut partial = false;
        // SGLang exposes an optional live server info endpoint with the
        // configured sequence limit. Unsupported versions degrade to the
        // models-list facts above.
        if self.kind == ProviderType::Sglang
            && request.level >= super::types::DiscoveryLevel::Standard
            && let Some(target) = request.model_id.as_deref()
        {
            let info_url = join_url(&sglang_root(&request.endpoint), "get_server_info");
            match optional_get(&*self.http, &info_url, &head.values, request.timeout).await {
                Ok(Some(info)) => {
                    let source = CapabilitySource::new("sglang.server_info", "SGLang server info")
                        .at(info_url);
                    let facts = collect_object_evidence(
                        &info,
                        &source,
                        &request.provider_id,
                        Utc::now(),
                        CapabilityScope::RuntimeInstance,
                        EvidenceConfidence::Advertised,
                    );
                    if !facts.is_empty() {
                        merge_model_evidence(
                            &mut models,
                            target,
                            &request.provider_id,
                            facts,
                            &mut warnings,
                        );
                    }
                }
                Ok(None) => {
                    partial = true;
                    warnings.push(
                        "SGLang /get_server_info is not supported by this deployment".to_string(),
                    );
                }
                Err(error) => {
                    partial = true;
                    warnings.push(format!("SGLang /get_server_info failed: {error}"));
                }
            }
        }
        for model in &mut models {
            if !warnings.is_empty() {
                model.warnings.extend(warnings.clone());
            }
        }
        Ok(CapabilityDiscoveryResult {
            models,
            warnings,
            partial,
            ..Default::default()
        })
    }
}

/// NVIDIA NIM adapter: model identity from `/models`, optional deployment
/// metadata probes at standard/comprehensive levels. Missing optional probes
/// are warnings, never fabricated limits.
pub struct NvidiaNimProvider {
    http: Arc<dyn DiscoveryHttp>,
}

impl NvidiaNimProvider {
    /// Build the adapter.
    pub fn new(http: Arc<dyn DiscoveryHttp>) -> Self {
        Self { http }
    }
}

#[async_trait]
impl CapabilityProvider for NvidiaNimProvider {
    fn provider_type(&self) -> ProviderType {
        ProviderType::NvidiaNim
    }

    async fn discover(
        &self,
        request: &CapabilityDiscoveryRequest,
    ) -> Result<CapabilityDiscoveryResult, CapabilityError> {
        let head = Headers::for_request(request);
        let url = openai_models_url(&request.endpoint);
        let body = execute_get(&*self.http, &url, &head.values, request.timeout).await?;
        let mut models = parse_models_list(
            &body,
            ProviderType::NvidiaNim,
            &request.provider_id,
            &url,
            Utc::now(),
        )?;
        if let Some(wanted) = request.model_id.as_deref() {
            models.retain(|model| model.model_id == wanted);
            if models.is_empty() {
                models.push(ModelCapabilities::unknown(wanted, &request.provider_id));
            }
        }
        let mut warnings = Vec::new();
        let mut partial = false;
        let probes: &[&str] = if request.level >= super::types::DiscoveryLevel::Comprehensive {
            &["", "/metadata", "/manifest"]
        } else if request.level >= super::types::DiscoveryLevel::Standard {
            &["", "/metadata"]
        } else {
            &[]
        };
        if !probes.is_empty() {
            let base = models_base(&request.endpoint);
            // Probe the explicitly requested model, and at comprehensive level
            // a bounded number of models when listing.
            let limit = match request.model_id {
                Some(_) => models.len(),
                None if request.level >= super::types::DiscoveryLevel::Comprehensive => {
                    models.len().min(8)
                }
                None => 0,
            };
            let mut targets: Vec<String> = models
                .iter()
                .take(limit)
                .map(|model| model.model_id.clone())
                .collect();
            if let Some(wanted) = request.model_id.as_deref()
                && !targets.iter().any(|id| id == wanted)
            {
                targets.push(wanted.to_string());
            }
            for model_id in targets {
                let encoded = encode_path_segment(&model_id);
                for suffix in probes {
                    let probe_url = if suffix.is_empty() {
                        join_url(&base, &format!("models/{encoded}"))
                    } else {
                        join_url(&base, &format!("models/{encoded}{suffix}"))
                    };
                    match optional_get(&*self.http, &probe_url, &head.values, request.timeout).await
                    {
                        Ok(Some(metadata)) => {
                            let source =
                                CapabilitySource::new("nvidia_nim.metadata", "NVIDIA NIM metadata")
                                    .at(probe_url.clone());
                            let facts = collect_object_evidence(
                                &metadata,
                                &source,
                                &request.provider_id,
                                Utc::now(),
                                CapabilityScope::Deployment,
                                EvidenceConfidence::Advertised,
                            );
                            if !facts.is_empty() {
                                merge_model_evidence(
                                    &mut models,
                                    &model_id,
                                    &request.provider_id,
                                    facts,
                                    &mut warnings,
                                );
                            }
                        }
                        Ok(None) => {
                            partial = true;
                            warnings.push(format!(
                                "NVIDIA NIM metadata endpoint {probe_url} is not supported"
                            ));
                        }
                        Err(error) => {
                            partial = true;
                            warnings.push(format!(
                                "NVIDIA NIM metadata probe {probe_url} failed: {error}"
                            ));
                        }
                    }
                }
            }
        }
        for model in &mut models {
            model.warnings.extend(warnings.clone());
        }
        Ok(CapabilityDiscoveryResult {
            models,
            warnings,
            partial,
            ..Default::default()
        })
    }
}

/// Anthropic Messages API adapter. Anthropic does not normally publish context
/// windows on `/v1/models`; when no field is present the limit stays unknown.
pub struct AnthropicProvider {
    http: Arc<dyn DiscoveryHttp>,
}

impl AnthropicProvider {
    /// Build the adapter.
    pub fn new(http: Arc<dyn DiscoveryHttp>) -> Self {
        Self { http }
    }
}

#[async_trait]
impl CapabilityProvider for AnthropicProvider {
    fn provider_type(&self) -> ProviderType {
        ProviderType::Anthropic
    }

    async fn discover(
        &self,
        request: &CapabilityDiscoveryRequest,
    ) -> Result<CapabilityDiscoveryResult, CapabilityError> {
        let head = Headers::anthropic(request);
        let base = anthropic_base(&request.endpoint);
        let url = join_url(&base, "v1/models");
        let body = execute_get(&*self.http, &url, &head.values, request.timeout).await?;
        let mut models = parse_models_list(
            &body,
            ProviderType::Anthropic,
            &request.provider_id,
            &url,
            Utc::now(),
        )?;
        if let Some(wanted) = request.model_id.as_deref() {
            models.retain(|model| model.model_id == wanted);
            if models.is_empty() {
                models.push(ModelCapabilities::unknown(wanted, &request.provider_id));
            }
        }
        let mut warnings = Vec::new();
        if request.level >= super::types::DiscoveryLevel::Standard
            && let Some(wanted) = request.model_id.as_deref()
        {
            let model_url = join_url(&url, &encode_path_segment(wanted));
            match optional_get(&*self.http, &model_url, &head.values, request.timeout).await {
                Ok(Some(metadata)) => {
                    let source =
                        CapabilitySource::new("anthropic.model", "Anthropic model").at(model_url);
                    let facts = collect_object_evidence(
                        &metadata,
                        &source,
                        &request.provider_id,
                        Utc::now(),
                        CapabilityScope::Provider,
                        EvidenceConfidence::Advertised,
                    );
                    if !facts.is_empty() {
                        merge_model_evidence(
                            &mut models,
                            wanted,
                            &request.provider_id,
                            facts,
                            &mut warnings,
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => warnings.push(format!("Anthropic model metadata failed: {error}")),
            }
        }
        for model in &mut models {
            model.warnings.extend(warnings.clone());
        }
        Ok(CapabilityDiscoveryResult {
            partial: !warnings.is_empty(),
            models,
            warnings,
            ..Default::default()
        })
    }
}

/// Ollama adapter: `/api/tags` identities and `/api/show` model metadata.
pub struct OllamaProvider {
    http: Arc<dyn DiscoveryHttp>,
}

impl OllamaProvider {
    /// Build the adapter.
    pub fn new(http: Arc<dyn DiscoveryHttp>) -> Self {
        Self { http }
    }
}

#[async_trait]
impl CapabilityProvider for OllamaProvider {
    fn provider_type(&self) -> ProviderType {
        ProviderType::Ollama
    }

    async fn discover(
        &self,
        request: &CapabilityDiscoveryRequest,
    ) -> Result<CapabilityDiscoveryResult, CapabilityError> {
        let head = Headers::for_request(request);
        let base = request.endpoint.trim_end_matches('/');
        let root = base.strip_suffix("/v1").unwrap_or(base);
        let tags_url = join_url(root, "api/tags");
        let body = execute_get(&*self.http, &tags_url, &head.values, request.timeout).await?;
        let mut models = parse_tags_list(&body, &request.provider_id, &tags_url);
        if let Some(wanted) = request.model_id.as_deref() {
            models.retain(|model| model.model_id == wanted);
            if models.is_empty() {
                models.push(ModelCapabilities::unknown(wanted, &request.provider_id));
            }
        }
        let mut warnings = Vec::new();
        let mut partial = false;
        if request.level >= super::types::DiscoveryLevel::Standard {
            let targets: Vec<String> = match request.model_id.as_deref() {
                Some(wanted) => vec![wanted.to_string()],
                None if request.level >= super::types::DiscoveryLevel::Comprehensive => models
                    .iter()
                    .take(8)
                    .map(|model| model.model_id.clone())
                    .collect(),
                None => Vec::new(),
            };
            for target in targets {
                let show_url = join_url(root, "api/show");
                let body = json!({ "name": target });
                match optional_post(&*self.http, &show_url, &head.values, &body, request.timeout)
                    .await
                {
                    Ok(Some(shown)) => {
                        let source =
                            CapabilitySource::new("ollama.show", "Ollama /api/show").at(show_url);
                        let mut facts = Vec::new();
                        if let Some(info) = shown.get("model_info").and_then(Value::as_object) {
                            for (key, value) in info {
                                if key.ends_with(".context_length")
                                    && let Some(tokens) = positive_u64(value)
                                {
                                    facts.push(CapabilityEvidence {
                                        capability: CAP_CONTEXT_TOTAL.to_string(),
                                        value: Value::from(tokens),
                                        raw_value: Some(value.clone()),
                                        source: source.clone(),
                                        scope: CapabilityScope::Model,
                                        confidence: EvidenceConfidence::Advertised,
                                        observed_at: Some(Utc::now()),
                                        stale: false,
                                    });
                                }
                            }
                        }
                        if let Some(parameters) = shown.get("parameters").and_then(Value::as_str)
                            && let Some(num_ctx) = parse_num_ctx(parameters)
                        {
                            facts.push(CapabilityEvidence {
                                capability: CAP_CONTEXT_TOTAL.to_string(),
                                value: Value::from(num_ctx),
                                raw_value: Some(Value::String(parameters.to_string())),
                                source: source.clone(),
                                scope: CapabilityScope::Deployment,
                                confidence: EvidenceConfidence::Advertised,
                                observed_at: Some(Utc::now()),
                                stale: false,
                            });
                        }
                        facts.extend(capability_flags(&shown, &source, Utc::now()));
                        if !facts.is_empty() {
                            merge_model_evidence(
                                &mut models,
                                &target,
                                &request.provider_id,
                                facts,
                                &mut warnings,
                            );
                        }
                    }
                    Ok(None) => {
                        partial = true;
                        warnings.push(format!("Ollama model {target} was not found"));
                    }
                    Err(error) => {
                        partial = true;
                        warnings.push(format!("Ollama /api/show for {target} failed: {error}"));
                    }
                }
            }
        }
        for model in &mut models {
            model.warnings.extend(warnings.clone());
        }
        Ok(CapabilityDiscoveryResult {
            models,
            warnings,
            partial,
            ..Default::default()
        })
    }
}

/// Hugging Face repository metadata resolver. Values are advertised model
/// configuration, not proof of a deployment's runtime allocation.
pub struct HuggingFaceProvider {
    http: Arc<dyn DiscoveryHttp>,
}

impl HuggingFaceProvider {
    /// Build the adapter.
    pub fn new(http: Arc<dyn DiscoveryHttp>) -> Self {
        Self { http }
    }
}

#[async_trait]
impl CapabilityProvider for HuggingFaceProvider {
    fn provider_type(&self) -> ProviderType {
        ProviderType::HuggingFace
    }

    async fn discover(
        &self,
        request: &CapabilityDiscoveryRequest,
    ) -> Result<CapabilityDiscoveryResult, CapabilityError> {
        let Some(model_id) = request.model_id.as_deref() else {
            return Ok(CapabilityDiscoveryResult {
                warnings: vec![
                    "Hugging Face discovery needs a model id; list discovery is not supported"
                        .to_string(),
                ],
                partial: true,
                ..Default::default()
            });
        };
        let head = Headers::for_request(request);
        let base = request.endpoint.trim_end_matches('/');
        let config_url = join_url(base, &format!("{model_id}/raw/main/config.json"));
        let body = execute_get(&*self.http, &config_url, &head.values, request.timeout).await?;
        let source =
            CapabilitySource::new("huggingface.config", "Hugging Face config.json").at(config_url);
        let mut facts = collect_object_evidence(
            &body,
            &source,
            &request.provider_id,
            Utc::now(),
            CapabilityScope::Model,
            EvidenceConfidence::Advertised,
        );
        if body.get("vision_config").is_some() {
            facts.push(CapabilityEvidence {
                capability: "modality.input".to_string(),
                value: json!(["image"]),
                raw_value: None,
                source: source.clone(),
                scope: CapabilityScope::Model,
                confidence: EvidenceConfidence::Advertised,
                observed_at: Some(Utc::now()),
                stale: false,
            });
        }
        let mut warnings = Vec::new();
        let mut partial = false;
        let tokenizer_url = join_url(base, &format!("{model_id}/raw/main/tokenizer_config.json"));
        match optional_get(&*self.http, &tokenizer_url, &head.values, request.timeout).await {
            Ok(Some(config)) => {
                if let Some(value) = config.get("model_max_length").and_then(positive_u64)
                    && value <= 100_000_000
                {
                    let source = CapabilitySource::new(
                        "huggingface.tokenizer_config",
                        "Hugging Face tokenizer_config.json",
                    )
                    .at(tokenizer_url);
                    facts.push(CapabilityEvidence {
                        capability: CAP_CONTEXT_TOTAL.to_string(),
                        value: Value::from(value),
                        raw_value: config.get("model_max_length").cloned(),
                        source,
                        scope: CapabilityScope::Model,
                        confidence: EvidenceConfidence::Advertised,
                        observed_at: Some(Utc::now()),
                        stale: false,
                    });
                }
            }
            Ok(None) => partial = true,
            Err(error) => {
                partial = true;
                warnings.push(format!("Hugging Face tokenizer config failed: {error}"));
            }
        }
        let mut model = resolve_capabilities(
            model_id,
            &request.provider_id,
            &facts,
            &super::types::CapabilityOverrides::default(),
        );
        model.warnings = warnings.clone();
        Ok(CapabilityDiscoveryResult {
            models: vec![model],
            warnings,
            partial,
            ..Default::default()
        })
    }
}

/// GGUF metadata adapter. Reads the file header only and records model-scoped
/// advertised facts, never runtime allocation.
pub struct GgufProvider;

#[async_trait]
impl CapabilityProvider for GgufProvider {
    fn provider_type(&self) -> ProviderType {
        ProviderType::Gguf
    }

    async fn discover(
        &self,
        request: &CapabilityDiscoveryRequest,
    ) -> Result<CapabilityDiscoveryResult, CapabilityError> {
        let path = request
            .model_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| request.endpoint.clone());
        if path.trim().is_empty() {
            return Err(CapabilityError::Other(
                "GGUF discovery needs a file path".to_string(),
            ));
        }
        if path.starts_with("http://") || path.starts_with("https://") {
            return Err(CapabilityError::Unsupported(
                "GGUF discovery reads a local file".to_string(),
            ));
        }
        let read_path = path.clone();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(read_path))
            .await
            .map_err(|error| CapabilityError::Other(error.to_string()))?
            .map_err(|_error| CapabilityError::NotFound)?;
        let metadata = gguf::read_metadata(&bytes)
            .map_err(|error| CapabilityError::Parse(error.to_string()))?;
        let facts = gguf::evidence_from_metadata(&metadata, &path, Some(Utc::now()));
        let model_id = request.model_id.clone().unwrap_or_else(|| path.clone());
        let model = resolve_capabilities(
            &model_id,
            &request.provider_id,
            &facts,
            &super::types::CapabilityOverrides::default(),
        );
        Ok(CapabilityDiscoveryResult {
            models: vec![model],
            ..Default::default()
        })
    }
}

fn merge_model_evidence(
    models: &mut [ModelCapabilities],
    model_id: &str,
    provider_id: &str,
    facts: Vec<CapabilityEvidence>,
    warnings: &mut Vec<String>,
) {
    let Some(index) = models.iter().position(|model| {
        model.model_id == model_id || model.model_id.eq_ignore_ascii_case(model_id)
    }) else {
        warnings.push(format!("metadata returned for unknown model {model_id}"));
        return;
    };
    let mut evidence = models[index].evidence.clone();
    evidence.extend(facts);
    let warnings_for_model = models[index].warnings.clone();
    let mut resolved = resolve_capabilities(
        &models[index].model_id,
        provider_id,
        &evidence,
        &super::types::CapabilityOverrides::default(),
    );
    resolved.warnings = warnings_for_model;
    // Diagnostics accumulated from probes survive re-resolution.
    let old = std::mem::take(&mut models[index].diagnostics);
    resolved.diagnostics.extend(old);
    models[index] = resolved;
}

fn parse_models_list(
    body: &Value,
    kind: ProviderType,
    provider_id: &str,
    url: &str,
    observed_at: DateTime<Utc>,
) -> Result<Vec<ModelCapabilities>, CapabilityError> {
    let entries = model_entries(body)
        .ok_or_else(|| CapabilityError::Parse("expected a model list array".to_string()))?;
    let source = CapabilitySource::new(format!("{}.models", kind.as_str()), "GET /models")
        .at(url.to_string());
    let mut models = Vec::with_capacity(entries.len());
    for entry in entries {
        let (id, object) = match entry {
            Value::String(id) => (id.clone(), None),
            Value::Object(_) => {
                let Some(id) = entry
                    .get("id")
                    .or_else(|| entry.get("name"))
                    .or_else(|| entry.get("model"))
                    .or_else(|| entry.get("model_id"))
                    .and_then(Value::as_str)
                else {
                    return Err(CapabilityError::Parse(
                        "model entry has no string id".to_string(),
                    ));
                };
                (id.to_string(), Some(entry))
            }
            _ => {
                return Err(CapabilityError::Parse(
                    "model entry is neither a string nor an object".to_string(),
                ));
            }
        };
        let mut facts = Vec::new();
        if let Some(object) = object {
            facts = collect_object_evidence(
                object,
                &source,
                provider_id,
                observed_at,
                CapabilityScope::Provider,
                EvidenceConfidence::Advertised,
            );
        }
        models.push(resolve_capabilities(
            &id,
            provider_id,
            &facts,
            &super::types::CapabilityOverrides::default(),
        ));
    }
    Ok(models)
}

fn parse_tags_list(body: &Value, provider_id: &str, _url: &str) -> Vec<ModelCapabilities> {
    let Some(entries) = body
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| body.as_array())
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let id = entry
                .get("name")
                .or_else(|| entry.get("model"))
                .and_then(Value::as_str)?
                .to_string();
            let facts: Vec<CapabilityEvidence> = Vec::new();
            Some(resolve_capabilities(
                &id,
                provider_id,
                &facts,
                &super::types::CapabilityOverrides::default(),
            ))
        })
        .collect()
}

fn model_entries(body: &Value) -> Option<&[Value]> {
    if let Some(entries) = body.get("data").and_then(Value::as_array) {
        return Some(entries);
    }
    if let Some(entries) = body.get("models").and_then(Value::as_array) {
        return Some(entries);
    }
    body.as_array().map(Vec::as_slice)
}

/// Extract evidence from a model list object or metadata document. Only
/// explicitly named fields become evidence; absent fields stay absent.
pub(crate) fn collect_object_evidence(
    value: &Value,
    source: &CapabilitySource,
    _provider_id: &str,
    observed_at: DateTime<Utc>,
    default_scope: CapabilityScope,
    default_confidence: EvidenceConfidence,
) -> Vec<CapabilityEvidence> {
    let mut out = Vec::new();
    let Some(object) = value.as_object() else {
        return out;
    };
    let push_tokens = |out: &mut Vec<CapabilityEvidence>,
                       capability: &str,
                       raw: &Value,
                       scope: CapabilityScope| {
        if let Some(tokens) = positive_u64(raw) {
            out.push(CapabilityEvidence {
                capability: capability.to_string(),
                value: Value::from(tokens),
                raw_value: Some(raw.clone()),
                source: source.clone(),
                scope,
                confidence: default_confidence,
                observed_at: Some(observed_at),
                stale: false,
            });
        }
    };
    const TOTAL_KEYS: &[&str] = &[
        "context_length",
        "context_window",
        "max_context_length",
        "context_size",
        "max_sequence_length",
        "max_seq_len",
        "model_max_length",
        "n_ctx",
        "max_total_tokens",
        "max_position_embeddings",
        "n_positions",
        "seq_length",
        "context_len",
    ];
    const DEPLOYMENT_KEYS: &[&str] = &["max_model_len", "num_ctx", "configured_context_length"];
    const INPUT_KEYS: &[&str] = &[
        "max_input_tokens",
        "input_token_limit",
        "max_prompt_tokens",
        "prompt_token_limit",
    ];
    const OUTPUT_KEYS: &[&str] = &[
        "max_output_tokens",
        "max_completion_tokens",
        "output_token_limit",
        "max_output_len",
    ];

    for key in TOTAL_KEYS {
        if let Some(raw) = object.get(*key) {
            push_tokens(&mut out, CAP_CONTEXT_TOTAL, raw, default_scope);
        }
    }
    for key in DEPLOYMENT_KEYS {
        if let Some(raw) = object.get(*key) {
            push_tokens(
                &mut out,
                CAP_CONTEXT_TOTAL,
                raw,
                CapabilityScope::Deployment,
            );
        }
    }
    for key in INPUT_KEYS {
        if let Some(raw) = object.get(*key) {
            push_tokens(&mut out, CAP_CONTEXT_INPUT, raw, default_scope);
        }
    }
    for key in OUTPUT_KEYS {
        if let Some(raw) = object.get(*key) {
            push_tokens(
                &mut out,
                CAP_GENERATION_OUTPUT,
                raw,
                CapabilityScope::Provider,
            );
        }
    }
    if let Some(top) = object.get("top_provider").and_then(Value::as_object) {
        for key in TOTAL_KEYS {
            if let Some(raw) = top.get(*key) {
                push_tokens(&mut out, CAP_CONTEXT_TOTAL, raw, CapabilityScope::Provider);
            }
        }
        if let Some(raw) = top.get("max_completion_tokens") {
            push_tokens(
                &mut out,
                CAP_GENERATION_OUTPUT,
                raw,
                CapabilityScope::Provider,
            );
        }
    }
    if let Some(architecture) = object.get("architecture").and_then(Value::as_object) {
        for key in TOTAL_KEYS {
            if let Some(raw) = architecture.get(*key) {
                push_tokens(&mut out, CAP_CONTEXT_TOTAL, raw, CapabilityScope::Model);
            }
        }
        for (key, capability) in [
            ("input_modalities", "modality.input"),
            ("output_modalities", "modality.output"),
        ] {
            if let Some(list) = architecture.get(key) {
                out.push(CapabilityEvidence {
                    capability: capability.to_string(),
                    value: list.clone(),
                    raw_value: Some(list.clone()),
                    source: source.clone(),
                    scope: CapabilityScope::Model,
                    confidence: default_confidence,
                    observed_at: Some(observed_at),
                    stale: false,
                });
            }
        }
    }
    for nested_key in ["runtime", "deployment", "deployment_profile"] {
        if let Some(nested) = object.get(nested_key).and_then(Value::as_object) {
            for key in TOTAL_KEYS.iter().chain(DEPLOYMENT_KEYS.iter()) {
                if let Some(raw) = nested.get(*key) {
                    push_tokens(
                        &mut out,
                        CAP_CONTEXT_TOTAL,
                        raw,
                        CapabilityScope::RuntimeInstance,
                    );
                }
            }
            if let Some(raw) = nested.get("backend") {
                out.push(CapabilityEvidence {
                    capability: "deployment.backend".to_string(),
                    value: raw.clone(),
                    raw_value: Some(raw.clone()),
                    source: source.clone(),
                    scope: CapabilityScope::RuntimeInstance,
                    confidence: default_confidence,
                    observed_at: Some(observed_at),
                    stale: false,
                });
            }
        }
    }
    if let Some(info) = object.get("model_info").and_then(Value::as_object) {
        for (key, raw) in info {
            if key.ends_with(".context_length") {
                push_tokens(&mut out, CAP_CONTEXT_TOTAL, raw, CapabilityScope::Model);
            }
        }
    }
    for key in ["input_modalities", "output_modalities"] {
        if let Some(raw) = object.get(key) {
            out.push(CapabilityEvidence {
                capability: key
                    .replace('_', ".")
                    .replace("input.modalities", "modality.input")
                    .replace("output.modalities", "modality.output"),
                value: raw.clone(),
                raw_value: Some(raw.clone()),
                source: source.clone(),
                scope: CapabilityScope::Model,
                confidence: default_confidence,
                observed_at: Some(observed_at),
                stale: false,
            });
        }
    }
    out.extend(capability_flags(value, source, observed_at));
    out
}

fn push_flag(
    out: &mut Vec<CapabilityEvidence>,
    source: &CapabilitySource,
    observed_at: DateTime<Utc>,
    capability: &str,
    value: Value,
) {
    if let Some(existing) = out.iter().find(|item| item.capability == capability) {
        let _ = existing;
        return;
    }
    out.push(CapabilityEvidence {
        capability: capability.to_string(),
        value,
        raw_value: None,
        source: source.clone(),
        scope: CapabilityScope::Model,
        confidence: EvidenceConfidence::Advertised,
        observed_at: Some(observed_at),
        stale: false,
    });
}

fn capability_flags(
    value: &Value,
    source: &CapabilitySource,
    observed_at: DateTime<Utc>,
) -> Vec<CapabilityEvidence> {
    let mut out = Vec::new();
    let Some(object) = value.as_object() else {
        return out;
    };
    // Only explicit booleans or lists are interpreted. Absence stays unknown.
    let capabilities = object.get("capabilities").and_then(Value::as_object);
    let bool_at = |keys: &[&str]| -> Option<bool> {
        if let Some(caps) = capabilities {
            for key in keys {
                if let Some(flag) = caps.get(*key).and_then(Value::as_bool) {
                    return Some(flag);
                }
            }
        }
        for key in keys {
            if let Some(flag) = object.get(*key).and_then(Value::as_bool) {
                return Some(flag);
            }
        }
        None
    };
    if let Some(flag) = bool_at(&[
        "tools",
        "function_calling",
        "supports_tools",
        "supports_function_calling",
    ]) {
        push_flag(
            &mut out,
            source,
            observed_at,
            "feature.tools",
            Value::Bool(flag),
        );
    }
    if let Some(flag) = bool_at(&["reasoning", "thinking", "supports_reasoning"]) {
        push_flag(
            &mut out,
            source,
            observed_at,
            "feature.reasoning",
            Value::Bool(flag),
        );
    }
    if let Some(flag) = bool_at(&["streaming", "supports_streaming"]) {
        push_flag(
            &mut out,
            source,
            observed_at,
            "feature.streaming",
            Value::Bool(flag),
        );
    }
    if let Some(flag) = bool_at(&[
        "structured_output",
        "structured_outputs",
        "supports_structured_output",
    ]) {
        push_flag(
            &mut out,
            source,
            observed_at,
            "feature.structured_output",
            Value::Bool(flag),
        );
    }
    if bool_at(&["vision", "supports_vision"]) == Some(true) {
        push_flag(
            &mut out,
            source,
            observed_at,
            "modality.input",
            json!(["image"]),
        );
    }
    if let Some(parameters) = object.get("supported_parameters").and_then(Value::as_array) {
        let has = |needle: &str| {
            parameters
                .iter()
                .filter_map(Value::as_str)
                .any(|value| value.eq_ignore_ascii_case(needle))
        };
        if has("tools") || has("tool_choice") || has("function_calling") {
            push_flag(
                &mut out,
                source,
                observed_at,
                "feature.tools",
                Value::Bool(true),
            );
        }
        if has("reasoning") || has("include_reasoning") {
            push_flag(
                &mut out,
                source,
                observed_at,
                "feature.reasoning",
                Value::Bool(true),
            );
        }
        if has("structured_outputs") || has("response_format") {
            push_flag(
                &mut out,
                source,
                observed_at,
                "feature.structured_output",
                Value::Bool(true),
            );
        }
    }
    // Ollama advertises an array of capability names.
    if let Some(list) = object.get("capabilities").and_then(Value::as_array) {
        for name in list.iter().filter_map(Value::as_str) {
            match name {
                "tools" => push_flag(
                    &mut out,
                    source,
                    observed_at,
                    "feature.tools",
                    Value::Bool(true),
                ),
                "thinking" | "reasoning" => push_flag(
                    &mut out,
                    source,
                    observed_at,
                    "feature.reasoning",
                    Value::Bool(true),
                ),
                "vision" => push_flag(
                    &mut out,
                    source,
                    observed_at,
                    "modality.input",
                    json!(["image"]),
                ),
                _ => {}
            }
        }
    }
    out
}

struct Headers {
    values: Vec<(String, String)>,
}

impl Headers {
    fn for_request(request: &CapabilityDiscoveryRequest) -> Self {
        let mut values = Vec::new();
        if let Some(key) = request.api_key.as_deref().filter(|key| !key.is_empty()) {
            values.push(("Authorization".to_string(), format!("Bearer {key}")));
        }
        Self { values }
    }

    fn anthropic(request: &CapabilityDiscoveryRequest) -> Self {
        let mut values = vec![("anthropic-version".to_string(), "2023-06-01".to_string())];
        if let Some(key) = request.api_key.as_deref().filter(|key| !key.is_empty()) {
            values.push(("x-api-key".to_string(), key.to_string()));
        }
        Self { values }
    }
}

fn check_status(response: HttpResponse, url: &str) -> Result<Value, CapabilityError> {
    match response.status {
        200..=299 => Ok(response.body),
        401 | 403 => Err(CapabilityError::Unauthorized),
        404 | 405 | 501 => Err(CapabilityError::NotFound),
        429 => Err(CapabilityError::Http("rate limited".to_string())),
        status => Err(CapabilityError::Http(format!("HTTP {status} from {url}"))),
    }
}

async fn execute_get(
    http: &dyn DiscoveryHttp,
    url: &str,
    headers: &[(String, String)],
    timeout: Duration,
) -> Result<Value, CapabilityError> {
    let response = http.request("GET", url, headers, None, timeout).await?;
    check_status(response, url)
}

async fn optional_get(
    http: &dyn DiscoveryHttp,
    url: &str,
    headers: &[(String, String)],
    timeout: Duration,
) -> Result<Option<Value>, CapabilityError> {
    let response = http.request("GET", url, headers, None, timeout).await?;
    match response.status {
        200..=299 => Ok(Some(response.body)),
        404 | 405 | 501 => Ok(None),
        401 | 403 => Err(CapabilityError::Unauthorized),
        _ => Ok(None),
    }
}

async fn optional_post(
    http: &dyn DiscoveryHttp,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
    timeout: Duration,
) -> Result<Option<Value>, CapabilityError> {
    let response = http
        .request("POST", url, headers, Some(body), timeout)
        .await?;
    match response.status {
        200..=299 => Ok(Some(response.body)),
        404 | 405 | 501 => Ok(None),
        401 | 403 => Err(CapabilityError::Unauthorized),
        _ => Ok(None),
    }
}

fn positive_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|number| u64::try_from(number).ok()))
        .or_else(|| value.as_str()?.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
}

fn parse_num_ctx(parameters: &str) -> Option<u64> {
    parameters.lines().find_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix("num_ctx")?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        rest.trim().parse::<u64>().ok().filter(|value| *value > 0)
    })
}

fn openai_models_url(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if base.ends_with("/models") {
        base.to_string()
    } else {
        format!("{base}/models")
    }
}

fn models_base(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    base.strip_suffix("/models").unwrap_or(base).to_string()
}

fn anthropic_base(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    match base.strip_suffix("/v1") {
        Some(root) => root.to_string(),
        None => base.to_string(),
    }
}

fn sglang_root(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    base.strip_suffix("/v1").unwrap_or(base).to_string()
}

fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

fn encode_path_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn strip_provider(value: &str) -> &str {
    value.rsplit('/').next().unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct FakeHttp {
        routes: Arc<HashMap<String, (u16, Value)>>,
        calls: Arc<AtomicUsize>,
    }

    impl FakeHttp {
        fn new(routes: Vec<(&str, u16, Value)>) -> Self {
            Self {
                routes: Arc::new(
                    routes
                        .into_iter()
                        .map(|(url, status, body)| (url.to_string(), (status, body)))
                        .collect(),
                ),
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl DiscoveryHttp for FakeHttp {
        async fn request(
            &self,
            method: &str,
            url: &str,
            _headers: &[(String, String)],
            body: Option<&Value>,
            _timeout: Duration,
        ) -> Result<HttpResponse, CapabilityError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if method == "POST" {
                let key = format!("POST {url}");
                if let Some((status, value)) = self.routes.get(&key) {
                    return Ok(HttpResponse {
                        status: *status,
                        body: value.clone(),
                    });
                }
                let _ = body;
            }
            if let Some((status, body)) = self.routes.get(url) {
                return Ok(HttpResponse {
                    status: *status,
                    body: body.clone(),
                });
            }
            Ok(HttpResponse {
                status: 404,
                body: Value::Null,
            })
        }
    }

    #[test]
    fn openai_compatible_adapter_reads_only_explicit_fields() {
        let http = FakeHttp::new(vec![(
            "https://api.example/v1/models",
            200,
            json!({
                "data": [
                    {"id": "openai/gpt-4o", "context_length": 128000},
                    {"id": "prompt-only", "max_input_tokens": 16000},
                    {"id": "plain/model"}
                ]
            }),
        )]);
        let request = CapabilityDiscoveryRequest::list(
            "custom",
            ProviderType::OpenAiCompatible,
            "https://api.example/v1",
        );
        let result = futures::executor::block_on(
            OpenAiCompatibleProvider::new(ProviderType::OpenAiCompatible, Arc::new(http))
                .discover(&request),
        )
        .unwrap();
        assert_eq!(result.models.len(), 3);
        assert_eq!(result.models[0].context.effective_total_max, Some(128_000));
        assert_eq!(result.models[1].context.effective_total_max, None);
        assert_eq!(result.models[1].context.input_max, Some(16_000));
        assert_eq!(result.models[2].context.effective_total_max, None);
    }

    #[test]
    fn openai_unauthorized_and_malformed_are_errors() {
        let unauthorized = FakeHttp::new(vec![(
            "https://api.example/v1/models",
            401,
            json!({"error": "no"}),
        )]);
        let request = CapabilityDiscoveryRequest::list(
            "custom",
            ProviderType::OpenAiCompatible,
            "https://api.example/v1",
        );
        let error = futures::executor::block_on(
            OpenAiCompatibleProvider::new(ProviderType::OpenAiCompatible, Arc::new(unauthorized))
                .discover(&request),
        )
        .unwrap_err();
        assert_eq!(error, CapabilityError::Unauthorized);

        let malformed = FakeHttp::new(vec![(
            "https://api.example/v1/models",
            200,
            json!({"data": "not an array"}),
        )]);
        let error = futures::executor::block_on(
            OpenAiCompatibleProvider::new(ProviderType::OpenAiCompatible, Arc::new(malformed))
                .discover(&request),
        )
        .unwrap_err();
        assert!(matches!(error, CapabilityError::Parse(_)));
    }

    #[test]
    fn nvidia_nim_metadata_probe_adds_deployment_fact_and_missing_probe_warns() {
        let model = "nvidia/moonshotai/kimi-k3";
        let encoded = encode_path_segment(model);
        let list_url = "https://integrate.api.nvidia.com/v1/models";
        let meta_url = format!("https://integrate.api.nvidia.com/v1/models/{encoded}/metadata");
        let http = FakeHttp::new(vec![
            (list_url, 200, json!({"data": [{"id": model}]})),
            (
                &meta_url,
                200,
                json!({
                    "architecture": {"context_length": 1048576},
                    "runtime": {"max_model_len": 32768},
                    "backend": "trtllm"
                }),
            ),
        ]);
        let request = CapabilityDiscoveryRequest::model(
            "nvidia",
            ProviderType::NvidiaNim,
            "https://integrate.api.nvidia.com/v1",
            model,
        )
        .with_level(super::super::types::DiscoveryLevel::Standard);
        let result =
            futures::executor::block_on(NvidiaNimProvider::new(Arc::new(http)).discover(&request))
                .unwrap();
        assert_eq!(result.models.len(), 1);
        let caps = &result.models[0];
        assert_eq!(caps.context.architecture_max, Some(1_048_576));
        assert_eq!(caps.context.runtime_max, Some(32_768));
        assert_eq!(caps.context.effective_total_max, Some(32_768));
        assert!(
            result.partial,
            "the missing model metadata probe is partial"
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("not supported"))
        );
    }

    #[test]
    fn nvidia_fixture_without_metadata_leaves_context_unknown() {
        let http = FakeHttp::new(vec![(
            "https://integrate.api.nvidia.com/v1/models",
            200,
            json!({"data": [{"id": "nvidia/plain"}]}),
        )]);
        let request = CapabilityDiscoveryRequest::model(
            "nvidia",
            ProviderType::NvidiaNim,
            "https://integrate.api.nvidia.com/v1",
            "nvidia/plain",
        );
        let result =
            futures::executor::block_on(NvidiaNimProvider::new(Arc::new(http)).discover(&request))
                .unwrap();
        assert_eq!(result.models[0].context.effective_total_max, None);
        assert!(result.models[0].evidence.is_empty());
    }

    #[test]
    fn ollama_show_reads_declared_and_configured_limits() {
        let show_url = "http://localhost:11434/api/show";
        let http = FakeHttp::new(vec![
            (
                "http://localhost:11434/api/tags",
                200,
                json!({"models": [{"name": "llama3.2:latest"}]}),
            ),
            (
                &format!("POST {show_url}"),
                200,
                json!({
                    "model_info": {"llama.context_length": 131072},
                    "parameters": "num_ctx 8192\nstop <eos>",
                    "capabilities": ["completion", "tools", "vision"]
                }),
            ),
        ]);
        let request = CapabilityDiscoveryRequest::model(
            "ollama",
            ProviderType::Ollama,
            "http://localhost:11434",
            "llama3.2:latest",
        );
        let result =
            futures::executor::block_on(OllamaProvider::new(Arc::new(http)).discover(&request))
                .unwrap();
        let caps = &result.models[0];
        assert_eq!(caps.context.architecture_max, Some(131_072));
        assert_eq!(caps.context.runtime_max, Some(8_192));
        assert_eq!(caps.context.effective_total_max, Some(8_192));
        assert_eq!(caps.features.tools, Some(true));
        assert_eq!(caps.modalities.input, ["image"]);
    }

    #[test]
    fn hugging_face_config_is_advertised_model_scope() {
        let http = FakeHttp::new(vec![
            (
                "https://huggingface.co/org/model/raw/main/config.json",
                200,
                json!({"max_position_embeddings": 32768, "vision_config": {}}),
            ),
            (
                "https://huggingface.co/org/model/raw/main/tokenizer_config.json",
                200,
                json!({"model_max_length": 32768}),
            ),
        ]);
        let request = CapabilityDiscoveryRequest::model(
            "huggingface",
            ProviderType::HuggingFace,
            "https://huggingface.co",
            "org/model",
        );
        let result = futures::executor::block_on(
            HuggingFaceProvider::new(Arc::new(http)).discover(&request),
        )
        .unwrap();
        let caps = &result.models[0];
        assert_eq!(caps.context.effective_total_max, Some(32_768));
        assert_eq!(
            caps.context.effective_confidence,
            Some(EvidenceConfidence::Advertised)
        );
        assert_eq!(caps.modalities.input, ["image"]);
    }

    #[test]
    fn sglang_optional_server_info_failure_degrades_gracefully() {
        let http = FakeHttp::new(vec![(
            "http://localhost:30000/v1/models",
            200,
            json!({"data": [{"id": "model", "max_model_len": 16384}]}),
        )]);
        let request = CapabilityDiscoveryRequest::model(
            "sglang",
            ProviderType::Sglang,
            "http://localhost:30000/v1",
            "model",
        );
        let result = futures::executor::block_on(
            OpenAiCompatibleProvider::new(ProviderType::Sglang, Arc::new(http)).discover(&request),
        )
        .unwrap();
        assert_eq!(result.models[0].context.effective_total_max, Some(16_384));
        assert_eq!(result.models[0].context.runtime_max, Some(16_384));
        assert!(result.partial);
    }

    #[test]
    fn timeout_is_classified() {
        #[derive(Clone)]
        struct TimeoutHttp;
        #[async_trait]
        impl DiscoveryHttp for TimeoutHttp {
            async fn request(
                &self,
                _method: &str,
                _url: &str,
                _headers: &[(String, String)],
                _body: Option<&Value>,
                _timeout: Duration,
            ) -> Result<HttpResponse, CapabilityError> {
                Err(CapabilityError::Timeout)
            }
        }
        let request = CapabilityDiscoveryRequest::list(
            "custom",
            ProviderType::OpenAiCompatible,
            "https://api.example/v1",
        );
        let error = futures::executor::block_on(
            OpenAiCompatibleProvider::new(ProviderType::OpenAiCompatible, Arc::new(TimeoutHttp))
                .discover(&request),
        )
        .unwrap_err();
        assert_eq!(error, CapabilityError::Timeout);
    }
}
