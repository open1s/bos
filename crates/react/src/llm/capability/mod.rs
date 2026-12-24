//! Model capability discovery, evidence resolution, and context budgets.
//!
//! Provider adapters collect evidence with provenance; the resolver derives
//! scoped upper bounds; callers use the strictest applicable limit for
//! compaction and request admission.

pub mod cache;
pub mod gguf;
pub mod provider;
pub mod resolver;
pub mod service;
pub mod types;

pub use cache::{
    CacheLookup, CapabilityCache, CapabilityCacheConfig, default_cache_path, system_time_to_utc,
};
pub use provider::{
    AnthropicProvider, CapabilityDiscoveryRequest, CapabilityDiscoveryResult, CapabilityError,
    CapabilityProvider, CapabilityProviderRegistry, DEFAULT_DISCOVERY_TIMEOUT, DiscoveryHttp,
    GgufProvider, HttpResponse, HuggingFaceProvider, NvidiaNimProvider, OllamaProvider,
    OpenAiCompatibleProvider, ReqwestDiscoveryHttp,
};
pub use resolver::{
    CAP_CONTEXT_INPUT, CAP_CONTEXT_TOTAL, CAP_GENERATION_OUTPUT, resolve_capabilities,
    resolve_context,
};
pub use service::CapabilityService;
pub use types::{
    CapabilityDiagnostic, CapabilityEvidence, CapabilityOverrides, CapabilityScope,
    CapabilitySource, ContextBudget, ContextBudgetOutcome, ContextBudgetRequest,
    ContextCapabilities, ContextOverride, DiscoveryLevel, EvidenceConfidence,
    GenerationCapabilities, ModelCapabilities, ModelFeatures, ModelModalities, ProviderType,
    calculate_context_budget,
};
