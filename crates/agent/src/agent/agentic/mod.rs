//! The Agent type, its config, and the ReAct execution paths.

use crate::agent::context::{
    AgentReActApp, AgentReactContext, AgentSession, SteerMailbox, SteerMessage,
};
use crate::agent::hooks::{AgentHook, HookContext, HookDecision, HookEvent, HookRegistry};
use crate::agent::plugin::{AgentPlugin, PluginRegistry, StreamTokenWrapper};
use crate::capabilities::CapabilityCorrelation;
use crate::memory::{MemoryItem, MemoryStore, MetadataFilter};
use crate::session::AgentState;
use crate::tools::{FunctionTool, PlanItem, PlanStore};
use crate::{AgentError, LlmClient, StreamToken, Tool, ToolRegistry};
use async_trait::async_trait;
use bus::Bus;
use futures::{Stream, StreamExt};
use log::warn;
use react::LlmMessage;
use std::collections::{BTreeSet, HashSet};
use std::pin::Pin;
use std::sync::Arc;

use react::engine::{ReActEngine, ReActEngineBuilder};
use react::llm::vendor::{
    AnthropicVendor, DeepSeekVendor, LlmRouter, NvidiaVendor, OpenAiClient, OpenRouterVendor,
};
use react::llm::{
    ActionIntent, Content, LlmError as ReactLlmError, LlmResponse as ReactLlmResponse,
    TokenStream as ReactTokenStream, TokenStream,
};
use react::tool::registry::{AsyncTool, ToolVariant};
use react::tool::{Tool as ReactToolTrait, ToolError as ReactToolError};
use react::{CircuitBreakerConfig, LlmRequest, RateLimiterConfig, ReActResilience};

mod adapters;
mod discovery;
mod engine;
mod llm;

use adapters::{AsyncExtensibleToolAdapter, ExtensibleToolAdapter};
pub use llm::{LlmProvider, build_vendor};

// Simplified Agent API - Builder Pattern

/// Default number of memories a single run recalls when a [`MemoryStore`]
/// is attached with [`Agent::with_memory`].
pub const DEFAULT_MEMORY_RECALL_LIMIT: usize = 5;

/// The typed account of one turn's memory recall (issue #346).
#[derive(Debug, Clone, Default)]
pub struct MemoryRecallReport {
    /// The recalled hits, best first, with provenance and explanations.
    pub hits: Vec<crate::memory::RecallHit>,
    /// The exact block injected into the prompt, when anything was recalled.
    pub block: Option<String>,
    /// Why recall returned nothing, when it did.
    pub skip: Option<String>,
    /// Estimated tokens of the injected block (documented estimator).
    pub token_estimate: usize,
    /// Ranked candidates dropped by the token budget (issue #345).
    pub truncated: usize,
}

/// One immutable prompt assembly: the serialized prompt plus the typed recall
/// account it was built from (issue #346).
#[derive(Debug, Clone)]
pub struct PromptAssembly {
    /// The stable system prompt the request carries, without retrieved memory.
    pub system_prompt: String,
    /// The authored prompt before any placeholder cleanup.
    pub base_prompt: String,
    /// The typed memory recall account.
    pub memory: MemoryRecallReport,
}

/// Process-wide answers from the model-assisted intent classifier.
static INTENT_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<u64, ActionIntent>>,
> = std::sync::OnceLock::new();

fn intent_cache() -> &'static std::sync::Mutex<std::collections::HashMap<u64, ActionIntent>> {
    INTENT_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// One alternate LLM endpoint tried when the primary provider fails.
#[derive(Debug, Clone)]
#[qserde::Archive]
pub struct FallbackProvider {
    /// LLM API base URL of the fallback endpoint.
    pub base_url: String,
    /// API key for the fallback endpoint (empty when it needs none).
    pub api_key: String,
    /// Model identifier in `vendor/model` form, like [`AgentConfig::model`].
    pub model: String,
}

/// Agent builder for fluent configuration.
#[derive(Debug, Clone)]
#[qserde::Archive]
pub struct AgentConfig {
    /// Agent name.
    pub name: String,
    /// Model identifier in `vendor/model` form.
    pub model: String,
    /// LLM API base URL.
    pub base_url: String,
    /// LLM API key.
    pub api_key: String,
    /// System prompt prepended to every conversation.
    pub system_prompt: String,
    /// Whether [`Self::system_prompt`] is the WHOLE prompt.
    pub persona_complete: bool,
    /// Sampling temperature.
    pub temperature: f32,
    /// Optional completion token cap.
    pub max_tokens: Option<u32>,
    /// Per-request timeout in seconds.
    pub timeout_secs: u64,
    /// Retries after the first attempt when a provider failure is transient.
    pub max_retries: u32,
    /// Maximum ReAct steps before the run is stopped.
    pub max_steps: usize,
    /// Token ceiling for ONE compaction (summarizer) request's input.
    pub compaction_input_tokens: usize,
    /// The most text one tool result may add to the model context.
    pub tool_output_cap: usize,
    /// Offer the model a hosted web-search tool.
    pub web_search: bool,
    /// Run one response's tool calls concurrently instead of one at a time.
    pub parallel_tool_calls: bool,
    /// API protocol selection: `"chat"` (default, `/chat/completions`) or
    /// `"responses"` (`/v1/responses`). Kept as a string so it archives cleanly
    /// under qserde/rkyv.
    pub api_mode: String,
    /// Reasoning effort for reasoning models: `"low"`, `"medium"` (default), or
    /// `"high"`. Kept as an optional string so it archives cleanly under qserde/rkyv.
    pub reasoning_effort: Option<String>,
    /// Circuit breaker configuration for resilience
    pub circuit_breaker: Option<CircuitBreakerConfig>,
    /// Rate limiter configuration for resilience
    pub rate_limit: Option<RateLimiterConfig>,
    /// Fallback endpoints tried in order when the primary provider errors.
    /// Empty by default: each request goes to the primary alone.
    pub fallbacks: Vec<FallbackProvider>,
}

/// The persona every agent runs with until a host names a better one.
pub use crate::agent::prompts::DEFAULT_SYSTEM_PROMPT;

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            name: "agent".to_string(),
            model: "gpt-4".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: String::new(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            persona_complete: false,
            temperature: 0.7,
            max_tokens: None,
            timeout_secs: 60,
            max_retries: 3,
            max_steps: 10,
            compaction_input_tokens: 24_000,
            tool_output_cap: 0,
            web_search: false,
            parallel_tool_calls: false,
            api_mode: "chat".to_string(),
            reasoning_effort: None,
            circuit_breaker: None,
            rate_limit: None,
            fallbacks: Vec::new(),
        }
    }
}

/// Fluent setters, so a programmatic config reads like the Python/JS APIs:
/// `AgentConfig::default().name("assistant").model("openai/gpt-4o")`.
impl AgentConfig {
    /// Set the agent name.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
    /// Set the model identifier.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }
    /// Set the LLM base URL.
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }
    /// Set the LLM API key.
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = api_key.into();
        self
    }
    /// Set the system prompt.
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }
    /// Set the sampling temperature.
    pub fn temperature(mut self, temperature: f32) -> Self {
        self.temperature = temperature;
        self
    }
    /// Set the completion token cap.
    pub fn max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }
    /// Set the per-request timeout.
    pub fn timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }
    /// Set the maximum ReAct step count.
    pub fn max_steps(mut self, max_steps: usize) -> Self {
        self.max_steps = max_steps;
        self
    }

    /// Set the input-token ceiling for one compaction (summarizer) request.
    pub fn compaction_input_tokens(mut self, tokens: usize) -> Self {
        self.compaction_input_tokens = tokens;
        self
    }
    /// Set the most text one tool result may add to the model context.
    /// Zero keeps the engine default.
    pub fn tool_output_cap(mut self, cap: usize) -> Self {
        self.tool_output_cap = cap;
        self
    }
    /// Run one response's tool calls concurrently instead of one at a time.
    pub fn parallel_tool_calls(mut self, parallel: bool) -> Self {
        self.parallel_tool_calls = parallel;
        self
    }
    /// `"chat"` (default) or `"responses"`.
    pub fn api_mode(mut self, api_mode: impl Into<String>) -> Self {
        self.api_mode = api_mode.into();
        self
    }
    /// `"low"`, `"medium"` or `"high"`.
    pub fn reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self
    }
    /// Set the circuit-breaker configuration.
    pub fn circuit_breaker(mut self, config: CircuitBreakerConfig) -> Self {
        self.circuit_breaker = Some(config);
        self
    }
    /// Set the rate-limiter configuration.
    pub fn rate_limit(mut self, config: RateLimiterConfig) -> Self {
        self.rate_limit = Some(config);
        self
    }
    /// Append a fallback endpoint tried when the primary provider errors.
    pub fn fallback(mut self, provider: FallbackProvider) -> Self {
        self.fallbacks.push(provider);
        self
    }
}

/// One host-supplied prompt contribution that is active only when a turn
/// makes it relevant (issue #436).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionalPrompt {
    /// Owning extension id.
    pub owner: String,
    /// Display name of the owning extension.
    pub owner_name: String,
    /// Active package version, recorded in the request manifest.
    pub version: String,
    /// Trust level name (`builtin`, `verified`, `community`, `local`,
    /// `unknown`).
    pub trust: String,
    /// Contribution id, unique inside the owner.
    pub id: String,
    /// `prompt` or `context`, for diagnostics.
    pub kind: String,
    /// One-line contribution description.
    pub description: String,
    /// The body. Empty when the contribution was denied or over an install
    /// budget; `diagnostic` then carries the reason.
    pub text: String,
    /// Workspace-relative globs declared by the contribution.
    pub scope: Vec<String>,
    /// Lowercase task terms that make this contribution relevant.
    pub triggers: Vec<String>,
    /// Qualified commands owned by the extension; invoking one activates the
    /// extension's contributions explicitly.
    pub commands: Vec<String>,
    /// Model-facing tool names the extension contributes (qualified and local).
    /// Naming one in the task activates the extension's context even when the
    /// tool itself is withheld from the initial array (issues #435/#436).
    pub tools: Vec<String>,
    /// Sanitized namespace prefix every extension tool name starts with, without
    /// the trailing `__`.
    pub tool_namespace: String,
    /// Why the body is empty or shortened, when it is.
    pub diagnostic: Option<String>,
}

/// The cached prompt assembly and the task/revision key it was built for.
type SystemPromptCacheEntry = (
    String,
    Option<super::contributions::AgentContributionRevision>,
    Option<u64>,
    PromptAssembly,
);

/// Agent is the main abstraction for AI agents with LLM integration,
/// tool registries, and skill management.
#[qserde::Archive]
#[rkyv(crate = qserde::rkyv)]
pub struct Agent {
    config: AgentConfig,
    /// Send-side history ceiling for mid-turn compaction; 0 disables it.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    context_budget: usize,
    /// Per-tool overrides of the generic tool-result cap, by tool name.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    tool_output_caps: std::collections::HashMap<String, usize>,
    /// What the host classified the current turn as asking for.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    action_intent: std::sync::Mutex<Option<ActionIntent>>,
    /// The sampling this turn's invoked skill wrote over the build.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    skill_tune: std::sync::Mutex<crate::agent::tune::ModelTune>,
    /// The sampling the skills THIS RUN's `load_skill` opened wrote over it.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    loaded_skill_tune: Arc<std::sync::Mutex<crate::agent::tune::ModelTune>>,
    /// Turn/task/policy correlation the host changes at turn boundaries.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    capability_correlation: Arc<std::sync::Mutex<CapabilityCorrelation>>,
    /// The definitions a work turn carries initially. A host that never sets
    /// one keeps the historical broad array (issue #435).
    #[rkyv(with = qserde::rkyv::with::Skip)]
    initial_tool_scope: Option<react::tool::admission::InitialToolScope>,
    /// The immutable typed request the host assembled for this turn
    /// (issue #421). The same snapshot feeds diagnostics and the request.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    provider_request: std::sync::Mutex<Option<react::llm::ProviderRequest>>,
    /// Token usage from auxiliary requests this agent made on the host's
    /// behalf (the model-assisted intent classifier).
    #[rkyv(with = qserde::rkyv::with::Skip)]
    auxiliary_usage: std::sync::Mutex<react::telemetry::TokenUsage>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    llm: Arc<LlmProvider>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    registry: Option<Arc<ToolRegistry>>,
    /// The registry a turn currently runs, published when a capability
    /// composition replaces the raw one. Discovery reads this at call time so
    /// it cannot offer a capability the current workspace view dropped.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    registry_view: Arc<std::sync::RwLock<Option<Arc<ToolRegistry>>>>,
    /// Task-scoped Skill activation, composition and telemetry for this agent.
    /// One agent serves one session, so the runtime's task key is the session
    /// turn; it is reset at the start of every run.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    skill_runtime: Arc<std::sync::Mutex<crate::skills::SkillRuntime>>,
    /// Extension tools that can be added or removed while the agent is shared.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    live_tools: Arc<std::sync::RwLock<ToolRegistry>>,
    /// Extension prompt fragments that can change while the agent is shared.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    live_prompts: Arc<std::sync::RwLock<Vec<String>>>,
    /// Extension prompt/context contributions, activated per turn by the host
    /// (issue #436). They are not part of the standing system prompt.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    conditional_prompts: Arc<std::sync::RwLock<Vec<ConditionalPrompt>>>,
    /// Extension skills that can change while the agent is shared.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    live_skills: Arc<std::sync::RwLock<Vec<crate::skills::SkillContent>>>,
    /// Shared host-owned publication source for immutable extension contributions.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    contribution_projection: Option<super::contributions::AgentContributionProjection>,
    /// Whether skills are advertised as a catalogue rather than searched.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    skill_catalogue: bool,
    /// Tools kept out of the advertised array by exact name.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    deferred_tools: Vec<String>,
    /// Tools kept out of the advertised array by name prefix.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    deferred_prefixes: Vec<String>,
    /// Byte ceiling for the tool definitions one request's initial array
    /// carries. Zero selects the framework default.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    tool_schema_budget: usize,
    /// Names the byte budget must never withhold.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    required_tools: Vec<String>,
    /// Names the byte budget withheld from the current advertisement.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    schema_withheld: Arc<std::sync::RwLock<BTreeSet<String>>>,
    /// The ageing decision for the current turn, if one has been taken (issue
    /// #465).
    #[rkyv(with = qserde::rkyv::with::Skip)]
    aged_tools: Arc<std::sync::Mutex<Option<BTreeSet<String>>>>,
    #[rkyv(with = qserde::rkyv::with::Map<qserde::rkyv::with::AsString>)]
    skills_dir: Option<std::path::PathBuf>,
    skills: Vec<crate::skills::SkillContent>,
    resilience: ReActResilience,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    session: std::sync::Mutex<AgentSession>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    metrics: std::sync::Arc<crate::metrics::MetricsCollector>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    hooks: HookRegistry,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    plugins: PluginRegistry,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    bus: Option<Bus>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    memory: Option<Arc<dyn MemoryStore>>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    memory_recall_limit: usize,
    /// Metadata filter applied to memory recall, if any.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    memory_filter: Option<MetadataFilter>,
    /// Optional token budget for one recall (issue #345): top-K is bounded by
    /// tokens, not only item count.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    memory_token_budget: Option<usize>,
    /// Whether each completed exchange is stored in memory automatically.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    auto_remember: bool,
    /// Shared working plan maintained through the `update_plan` tool.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    plan: PlanStore,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    engine_cache: std::sync::Mutex<Option<ReActEngine<AgentReActApp>>>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    context_cache: std::sync::Mutex<Option<AgentReactContext>>,
    /// The last typed prompt assembly, keyed by task text, so the inject
    /// event and the request share one assembly instead of recalling memory
    /// twice. Cleared per turn and whenever memory changes. The assembly is
    /// the source of truth for diagnostics (issue #346): no consumer needs to
    /// re-derive inclusion from rendered strings.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    system_prompt_cache: std::sync::Mutex<Option<SystemPromptCacheEntry>>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    last_stream_tokens: std::sync::Mutex<Option<(u64, u64)>>,
    /// Cached prompt tokens from the same stream, when the provider reported them.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    last_stream_cache_tokens: std::sync::Mutex<Option<u64>>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    last_stream_tool_calls: std::sync::Mutex<u64>,
    #[rkyv(with = qserde::rkyv::with::Skip)]
    last_stream_tool_time: std::sync::Mutex<std::time::Duration>,
    /// Messages the host steered into the RUNNING turn, waiting for its next
    /// step; shared with the engine's app so the step can drain it.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    steers: Arc<SteerMailbox>,
    /// Optional host hook preserving results the context cap cut.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    tool_spill: Option<Arc<dyn react::engine::ToolSpill>>,
    /// Optional host hook keeping the full result the model was not sent.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    tool_result_sink: Option<Arc<dyn react::engine::ToolResultSink>>,
    /// The generation-policy pipeline (issue #466): mode, the immutable policy
    /// snapshot and the record of what it decided.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    generation_policy: Arc<crate::agent::generation::GenerationPipeline>,
    /// Optional Decision Intelligence hooks; `None` keeps the LLM-only path.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    decision_hooks: Option<Arc<dyn react::decision::DecisionHooks>>,
    /// Enabled Decision Intelligence runtime, when explicitly configured.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    decision_runtime: Option<Arc<react::decision::DecisionRuntime>>,
    /// Serialized tool-schema bytes the last model request carried.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    last_tools_schema_chars: Arc<std::sync::atomic::AtomicUsize>,
}

impl Agent {
    /// Create a new Agent with the given config and LLM client.
    pub fn new(config: AgentConfig, llm: Arc<LlmProvider>) -> Self {
        let metrics = Arc::new(crate::metrics::MetricsCollector::new());
        let observer = Arc::new(crate::metrics::MetricsResilienceObserver::new(Arc::clone(
            &metrics,
        )));
        let resilience = ReActResilience::new(react::ResilienceConfig {
            circuit_breaker: config.circuit_breaker.clone().unwrap_or_default(),
            rate_limiter: config.rate_limit.clone().unwrap_or_default(),
        })
        .with_observer(observer);
        Self {
            config,
            context_budget: 0,
            tool_output_caps: std::collections::HashMap::new(),
            action_intent: std::sync::Mutex::new(None),
            skill_tune: std::sync::Mutex::new(crate::agent::tune::ModelTune::default()),
            loaded_skill_tune: Arc::new(std::sync::Mutex::new(
                crate::agent::tune::ModelTune::default(),
            )),
            capability_correlation: Arc::new(std::sync::Mutex::new(
                CapabilityCorrelation::default(),
            )),
            initial_tool_scope: None,
            provider_request: std::sync::Mutex::new(None),
            auxiliary_usage: std::sync::Mutex::new(react::telemetry::TokenUsage::default()),
            llm,
            registry: Some(Arc::new(ToolRegistry::new())),
            registry_view: Arc::new(std::sync::RwLock::new(None)),
            skill_runtime: Arc::new(std::sync::Mutex::new(crate::skills::SkillRuntime::new(
                Arc::new(crate::skills::SkillIndex::from_metadata(Vec::new())),
                crate::skills::TrustPolicy {
                    allowed_sources: [
                        crate::skills::SkillSource::User,
                        crate::skills::SkillSource::Builtin,
                        crate::skills::SkillSource::ThirdParty,
                        crate::skills::SkillSource::Federated,
                    ]
                    .into_iter()
                    .collect(),
                    require_publisher: true,
                },
                crate::skills::SkillLimits::default(),
            ))),
            live_tools: Arc::new(std::sync::RwLock::new(ToolRegistry::new())),
            live_prompts: Arc::new(std::sync::RwLock::new(Vec::new())),
            conditional_prompts: Arc::new(std::sync::RwLock::new(Vec::new())),
            live_skills: Arc::new(std::sync::RwLock::new(Vec::new())),
            contribution_projection: None,
            skill_catalogue: false,
            deferred_tools: Vec::new(),
            deferred_prefixes: Vec::new(),
            tool_schema_budget: 0,
            required_tools: Vec::new(),
            schema_withheld: Arc::new(std::sync::RwLock::new(BTreeSet::new())),
            aged_tools: Arc::new(std::sync::Mutex::new(None)),
            skills_dir: None,
            skills: Vec::new(),
            resilience,
            session: std::sync::Mutex::new(AgentSession::new()),
            metrics,
            hooks: HookRegistry::new(),
            plugins: PluginRegistry::new(),
            bus: None,
            memory: None,
            memory_recall_limit: DEFAULT_MEMORY_RECALL_LIMIT,
            memory_filter: None,
            memory_token_budget: None,
            auto_remember: false,
            plan: PlanStore::default(),
            engine_cache: std::sync::Mutex::new(None),
            context_cache: std::sync::Mutex::new(None),
            system_prompt_cache: std::sync::Mutex::new(None),
            last_stream_tokens: std::sync::Mutex::new(None),
            last_stream_cache_tokens: std::sync::Mutex::new(None),
            last_stream_tool_calls: std::sync::Mutex::new(0),
            last_stream_tool_time: std::sync::Mutex::new(std::time::Duration::ZERO),
            steers: Arc::new(SteerMailbox::new()),
            tool_spill: None,
            tool_result_sink: None,
            generation_policy: Arc::new(crate::agent::generation::GenerationPipeline::shipped()),
            decision_hooks: None,
            decision_runtime: None,
            last_tools_schema_chars: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// Attach explicit Decision Intelligence hooks. The hooks run only at
    /// their defined call sites and never execute tools or grant permissions.
    pub fn with_decision_hooks(mut self, hooks: Arc<dyn react::decision::DecisionHooks>) -> Self {
        self.decision_hooks = Some(hooks);
        self
    }

    /// Attach the enabled Decision Intelligence runtime from startup config.
    /// A disabled state is a no-op: no hooks are installed and no decision
    /// request is ever constructed.
    pub fn with_decision_runtime(mut self, state: &react::decision::DecisionRuntimeState) -> Self {
        let Some(runtime) = state.runtime() else {
            return self;
        };
        let engine: Arc<dyn react::decision::DecisionEngine> =
            Arc::clone(runtime) as Arc<dyn react::decision::DecisionEngine>;
        let mut integration = match runtime.config().mode {
            react::decision::AdoptionMode::Shadow => {
                react::decision::DecisionIntegration::shadow(engine)
            }
            react::decision::AdoptionMode::Flagged => {
                react::decision::DecisionIntegration::flagged(engine)
            }
        };
        if let Some(registry) = self.registry.clone() {
            integration = integration.with_risk_classifier(Arc::new(move |name| {
                let metadata = registry
                    .get(name)
                    .and_then(|tool| tool.metadata().cloned())
                    .or_else(|| {
                        registry
                            .get_async(name)
                            .and_then(|tool| tool.metadata().cloned())
                    })?;
                if !metadata.permissions.is_empty()
                    || metadata.side_effects.iter().any(|effect| effect != "read")
                {
                    return None;
                }
                match metadata.risk.as_deref()? {
                    "low" => Some(react::decision::DecisionRisk::Low),
                    "medium" => Some(react::decision::DecisionRisk::Medium),
                    "high" => Some(react::decision::DecisionRisk::High),
                    "critical" => Some(react::decision::DecisionRisk::Critical),
                    _ => None,
                }
            }));
        }
        let mut models = vec![self.config.model.clone()];
        for fallback in &self.config.fallbacks {
            if !models.contains(&fallback.model) {
                models.push(fallback.model.clone());
            }
        }
        let candidates = models
            .into_iter()
            .filter(|model| !model.trim().is_empty())
            .map(|model| react::decision::ModelCandidate {
                id: model.clone(),
                model_id: model,
                description: "Configured agent model".into(),
                context_limit: 0,
                supports_tools: false,
                supports_vision: false,
                available: true,
                estimated_cost_micros: 0,
                capabilities: Vec::new(),
            })
            .collect();
        integration = integration.with_model_candidates(candidates);
        self.decision_hooks = Some(Arc::new(integration));
        self.decision_runtime = Some(Arc::clone(runtime));
        self
    }

    /// The attached Decision Intelligence runtime, when enabled.
    pub fn decision_runtime(&self) -> Option<&Arc<react::decision::DecisionRuntime>> {
        self.decision_runtime.as_ref()
    }

    /// Whether decision hooks are installed.
    pub fn has_decision_hooks(&self) -> bool {
        self.decision_hooks.is_some()
    }

    /// Shared counter of the serialized tool-schema bytes the last model
    /// request actually carried (including core tools, discovery and reveals).
    pub fn tools_schema_counter(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.last_tools_schema_chars)
    }

    /// Create an agent from a programmatic [`AgentConfig`], constructing the
    /// LLM provider from `model` / `base_url` / `api_key`.
    ///
    /// This is the one-call path for code that configures an agent directly
    /// instead of loading TOML; it does not read the home config.
    ///
    /// ```
    /// use agent::{Agent, AgentConfig};
    /// let agent = Agent::from_config(AgentConfig::default().name("assistant"));
    /// assert_eq!(agent.config().name, "assistant");
    /// ```
    pub fn from_config(config: AgentConfig) -> Self {
        let mut llm = LlmProvider::new();
        let (vendor_name, vendor) = build_vendor(&config);
        llm.register_vendor(vendor_name, vendor);
        for provider in &config.fallbacks {
            if provider.model.trim().is_empty() || provider.base_url.trim().is_empty() {
                continue;
            }
            let mut fb_config = config.clone();
            fb_config.model = provider.model.clone();
            fb_config.base_url = provider.base_url.clone();
            fb_config.api_key = provider.api_key.clone();
            let (_, vendor) = build_vendor(&fb_config);
            llm.register_fallback(provider.model.clone(), vendor);
        }
        Self::new(config, Arc::new(llm))
    }

    /// Attach the host-owned contribution publication source to this Agent.
    ///
    /// Cloning the Agent clones the read-only projection handle, so both Agents
    /// observe the same host publication source. This does not change the
    /// existing live-overlay execution path.
    pub fn set_contribution_projection(
        &mut self,
        projection: super::contributions::AgentContributionProjection,
    ) {
        self.contribution_projection = Some(projection);
    }

    /// The attached host-owned contribution projection, if one is configured.
    #[must_use]
    pub fn contribution_projection(
        &self,
    ) -> Option<&super::contributions::AgentContributionProjection> {
        self.contribution_projection.as_ref()
    }

    /// Acquire one logical request view from the host publication authority.
    /// Agents without a Ferris contribution source continue without a view;
    /// an attached source that cannot pin generations fails closed.
    pub fn begin_request_view(
        &self,
    ) -> Result<
        Option<super::contributions::AgentRequestView>,
        super::contributions::AgentRequestViewError,
    > {
        let Some(projection) = self.contribution_projection.as_ref() else {
            return Ok(None);
        };
        let view = projection.begin_request_view()?;
        let legacy_tools = self
            .live_tools
            .read()
            .map_err(|_| {
                super::contributions::AgentRequestViewError::Admission(
                    "legacy tool registry lock is poisoned".to_string(),
                )
            })?
            .clone();
        let legacy_skills = self
            .live_skills
            .read()
            .map_err(|_| {
                super::contributions::AgentRequestViewError::Admission(
                    "legacy skill registry lock is poisoned".to_string(),
                )
            })?
            .clone();
        let legacy_prompts = self
            .live_prompts
            .read()
            .map_err(|_| {
                super::contributions::AgentRequestViewError::Admission(
                    "legacy prompt registry lock is poisoned".to_string(),
                )
            })?
            .clone();
        let legacy_conditional_prompts = self
            .conditional_prompts
            .read()
            .map_err(|_| {
                super::contributions::AgentRequestViewError::Admission(
                    "conditional prompt registry lock is poisoned".to_string(),
                )
            })?
            .clone();
        Ok(Some(view.with_legacy_overlay(
            legacy_tools,
            legacy_skills,
            legacy_prompts,
            legacy_conditional_prompts,
        )))
    }

    /// Every tool visible to one pinned request: base tools, the legacy host
    /// overlay captured at request assembly, and Ferris tools from its snapshot.
    pub fn all_tools_for_view(
        &self,
        view: &super::contributions::AgentRequestView,
    ) -> Vec<react::llm::LlmTool> {
        let mut tools: Vec<react::llm::LlmTool> = Vec::new();
        if let Some(registry) = self.registry.as_deref() {
            for (name, tool) in registry.iter() {
                tools.push(react::llm::LlmTool::function(
                    name.clone(),
                    tool.description(),
                    tool.json_schema(),
                ));
            }
            for name in registry.async_tool_names() {
                if let Some(tool) = registry.get_async(&name) {
                    tools.push(react::llm::LlmTool::function(
                        tool.name(),
                        tool.description(),
                        tool.json_schema(),
                    ));
                }
            }
        }
        let legacy_tools = view.legacy_tools().cloned().unwrap_or_else(|| {
            self.live_tools
                .read()
                .map(|tools| tools.clone())
                .unwrap_or_else(|_| ToolRegistry::new())
        });
        for (name, tool) in legacy_tools.iter() {
            tools.push(react::llm::LlmTool::function(
                name.clone(),
                tool.description(),
                tool.json_schema(),
            ));
        }
        for name in legacy_tools.async_tool_names() {
            if let Some(tool) = legacy_tools.get_async(&name) {
                tools.push(react::llm::LlmTool::function(
                    tool.name(),
                    tool.description(),
                    tool.json_schema(),
                ));
            }
        }
        tools.extend(view.snapshot().tools().iter().map(|tool| {
            react::llm::LlmTool::function(
                tool.name().to_owned(),
                tool.description().to_owned(),
                tool.schema().clone(),
            )
        }));
        tools.sort_by(|left, right| left.name.cmp(&right.name));
        tools.dedup_by(|left, right| left.name == right.name);
        tools
    }

    /// Conditional prompts captured at the same request boundary as the
    /// legacy overlay and Ferris publication snapshot.
    pub fn conditional_prompts_for_view(
        &self,
        view: &super::contributions::AgentRequestView,
    ) -> Vec<super::ConditionalPrompt> {
        let mut prompts = view
            .legacy_conditional_prompts()
            .map_or_else(|| self.conditional_prompts(), |prompts| prompts.to_vec());
        prompts.extend(view.snapshot().conditional_prompts().iter().cloned());
        prompts
    }

    /// Capability names from the same request-pinned tool set.
    pub fn capability_tool_names_for_view(
        &self,
        view: &super::contributions::AgentRequestView,
    ) -> Vec<String> {
        let mut names = Vec::new();
        if let Some(registry) = self.registry.as_deref() {
            names.extend(registry.list());
        }
        let legacy_tools = view.legacy_tools().cloned().unwrap_or_else(|| {
            self.live_tools
                .read()
                .map(|tools| tools.clone())
                .unwrap_or_else(|_| ToolRegistry::new())
        });
        names.extend(legacy_tools.list());
        names.extend(
            view.snapshot()
                .tools()
                .iter()
                .map(|tool| tool.name().to_owned()),
        );
        names.sort();
        names.dedup();
        names
    }

    /// Base and legacy skills plus the Ferris skills pinned by this request.
    pub fn all_skills_for_view(
        &self,
        view: &super::contributions::AgentRequestView,
    ) -> Vec<crate::skills::SkillContent> {
        let mut skills = self.skills.clone();
        if let Some(legacy_skills) = view.legacy_skills() {
            skills.extend(legacy_skills.iter().cloned());
        } else if let Ok(live) = self.live_skills.read() {
            skills.extend(live.iter().cloned());
        }
        skills.extend(view.snapshot().skills().iter().cloned());
        skills
    }

    /// The model-facing skill catalogue for one pinned request.
    pub fn model_skills_for_view(
        &self,
        view: &super::contributions::AgentRequestView,
    ) -> Vec<react::llm::Skill> {
        let mut skills: Vec<react::llm::Skill> = self
            .all_skills_for_view(view)
            .iter()
            .filter(|skill| !skill.metadata.user_only)
            .map(|skill| react::llm::Skill {
                category: skill.metadata.category.as_str().to_string(),
                name: skill.metadata.name.clone(),
                description: skill.metadata.description.clone(),
            })
            .collect();
        skills.sort_by(|left, right| left.name.cmp(&right.name));
        skills.dedup_by(|left, right| left.name == right.name);
        skills
    }

    /// Whether one pinned request should use on-demand skill discovery.
    pub(super) fn skill_search_for_view(
        &self,
        view: &super::contributions::AgentRequestView,
    ) -> bool {
        !self.skill_catalogue && !self.model_skills_for_view(view).is_empty()
    }

    /// Admit tools from one immutable request view under this Agent's normal
    /// scope, age and schema-budget rules.
    fn policy_withheld_names_for_view(
        &self,
        view: &super::contributions::AgentRequestView,
    ) -> HashSet<String> {
        let mut names = HashSet::new();
        {
            let mut take = |registry: &ToolRegistry| {
                for (name, tool) in registry.iter() {
                    if tool.deferred() || registry.is_mcp_tool(name) || self.is_deferred_tool(name)
                    {
                        names.insert(name.clone());
                    }
                }
                for name in registry.async_tool_names() {
                    if registry.is_mcp_tool(&name)
                        || self.is_deferred_tool(&name)
                        || registry
                            .get_async(&name)
                            .is_some_and(|tool| tool.deferred())
                    {
                        names.insert(name);
                    }
                }
            };
            if let Some(registry) = self.registry.as_deref() {
                take(registry);
            }
            if let Some(registry) = view.legacy_tools() {
                take(registry);
            }
        }
        for contribution in view.snapshot().tools() {
            if contribution.dispatch().deferred() || self.is_deferred_tool(contribution.name()) {
                names.insert(contribution.name().to_owned());
            }
        }
        names
    }

    pub(super) fn tool_admission_for_view(
        &self,
        view: &super::contributions::AgentRequestView,
    ) -> react::tool::admission::Admission {
        let tools = self.all_tools_for_view(view);
        let withheld = self.policy_withheld_names_for_view(view);
        self.admit_model_tools_from(&tools, &withheld)
    }

    /// Model-facing tools admitted for one immutable request view.
    pub fn model_tools_for_view(
        &self,
        view: &super::contributions::AgentRequestView,
    ) -> Vec<react::llm::LlmTool> {
        self.tool_admission_for_view(view).tools
    }

    /// Write a skill's `model:` tune over the build's own sampling.
    pub fn apply_sampling_tune(&self, tune: &crate::agent::tune::ModelTune) {
        write_sampling_tune(&self.skill_tune, &self.generation_policy, tune);
    }

    /// The sampling this turn's requests carry, every field resolved.
    pub fn sampling(&self) -> crate::agent::tune::Sampling {
        let mut resolved = crate::agent::tune::ModelTune {
            temperature: Some(self.config.temperature),
            max_tokens: self.config.max_tokens,
            reasoning_effort: self.config.reasoning_effort.clone(),
            api_mode: Some(self.config.api_mode.clone()),
        };
        if let Ok(slot) = self.skill_tune.lock() {
            resolved.overlay(&slot);
        }
        // The skills this run opened are more specific still: the model picked
        // one for the task in front of it, after the send decided the others.
        if let Ok(slot) = self.loaded_skill_tune.lock() {
            resolved.overlay(&slot);
        }
        crate::agent::tune::Sampling {
            temperature: resolved.temperature.unwrap_or(self.config.temperature),
            max_tokens: resolved.max_tokens,
            reasoning_effort: resolved.reasoning_effort,
            api_mode: resolved
                .api_mode
                .unwrap_or_else(|| self.config.api_mode.clone()),
        }
    }

    /// Classify the current turn for the engine's action contract.
    pub fn set_action_intent(&self, intent: ActionIntent) {
        if let Ok(mut slot) = self.action_intent.lock() {
            *slot = Some(intent);
        }
    }

    /// The shared turn/task/policy state capability shims read per call.
    pub fn capability_correlation(&self) -> Arc<std::sync::Mutex<CapabilityCorrelation>> {
        Arc::clone(&self.capability_correlation)
    }

    /// Update the capability-call correlation under its lock.
    pub fn update_capability_correlation(&self, update: impl FnOnce(&mut CapabilityCorrelation)) {
        if let Ok(mut correlation) = self.capability_correlation.lock() {
            update(&mut correlation);
        }
    }

    /// Name the Agent turn that owns subsequent capability calls.
    pub fn set_capability_turn(&self, turn: impl Into<String>) {
        let turn = turn.into();
        self.update_capability_correlation(|correlation| {
            correlation.turn = Some(capability::TurnId::new(turn));
        });
    }

    /// Attach the task subsequent capability calls belong to.
    pub fn set_capability_task(&self, task: impl Into<String>) {
        let task = task.into();
        self.update_capability_correlation(|correlation| {
            correlation.task = Some(capability::TaskId::new(task));
        });
    }

    /// Attach the policy decision that admitted subsequent capability calls.
    pub fn set_capability_policy(&self, policy: capability::PolicyDecisionRef) {
        self.update_capability_correlation(|correlation| {
            correlation.policy = Some(policy);
        });
    }

    /// Restrict the initial tool array to a host-declared core scope.
    /// Required tools remain available and specialists can be found on demand.
    pub fn set_initial_tool_scope(&mut self, scope: react::tool::admission::InitialToolScope) {
        self.initial_tool_scope = Some(scope);
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
    }

    /// The intent this turn was classified as, when the host classified it.
    fn classified_action_intent(&self) -> Option<ActionIntent> {
        self.action_intent.lock().ok().and_then(|intent| *intent)
    }

    /// The intent currently applied to a turn; `Unknown` applies no policy.
    pub fn action_intent(&self) -> ActionIntent {
        self.classified_action_intent().unwrap_or_default()
    }

    /// The generation-policy pipeline mounted on this agent (issue #466).
    pub fn generation_policy(&self) -> &Arc<crate::agent::generation::GenerationPipeline> {
        &self.generation_policy
    }

    /// Enable or disable generation-policy decisions for subsequent requests.
    pub fn set_generation_policy_mode(&self, mode: crate::agent::generation::Mode) {
        self.generation_policy.set_mode(mode);
    }

    /// Set the mode by configuration name (`"off"` or `"observe"`).
    pub fn set_generation_policy_mode_name(&self, name: &str) -> bool {
        match crate::agent::generation::Mode::from_name(name) {
            Some(mode) => {
                self.generation_policy.set_mode(mode);
                true
            }
            None => false,
        }
    }

    /// The newest generation-policy decision, when one has been recorded.
    pub fn generation_policy_decision(&self) -> Option<crate::agent::generation::Decision> {
        self.generation_policy.audit().latest()
    }

    /// Attach the immutable typed request for this turn (issue #421).
    pub fn set_provider_request(&self, request: Option<react::llm::ProviderRequest>) {
        if let Ok(mut slot) = self.provider_request.lock() {
            *slot = request;
        }
    }

    /// The typed request currently attached to this agent, if any.
    pub fn provider_request(&self) -> Option<react::llm::ProviderRequest> {
        self.provider_request
            .lock()
            .ok()
            .and_then(|request| request.clone())
    }

    /// A full typed snapshot for an auxiliary one-shot request (classifier or
    /// summarizer). Auxiliary calls are model calls too, so they carry the same
    /// immutable request shape (issue #427).
    pub(crate) fn auxiliary_provider_request(
        &self,
        input: react::llm::Content,
        system_prompt: String,
        max_tokens: Option<u32>,
        temperature: f32,
    ) -> react::llm::ProviderRequest {
        react::llm::ProviderRequest {
            model: self.config.model.clone(),
            system_prompt: Some(system_prompt),
            messages: vec![react::llm::LlmMessage::user(input.clone())],
            input,
            temperature: Some(temperature),
            max_tokens,
            reasoning_effort: self
                .config
                .reasoning_effort
                .as_deref()
                .map(react::llm::ReasoningEffort::from_name),
            api_mode: react::llm::ApiMode::from_name(&self.config.api_mode),
            ..Default::default()
        }
    }

    /// Complete the typed request with the exact system prompt, history, model
    /// and advertised tools of the call being built (issue #421). The returned
    /// value describes the request the provider will receive, not only the
    /// context metadata.
    pub fn describe_provider_request(
        &self,
        system_prompt: &str,
        tools: &[react::llm::LlmTool],
        history: &[react::llm::LlmMessage],
        input: &react::llm::Content,
        memory: Option<&MemoryRecallReport>,
    ) -> Option<react::llm::ProviderRequest> {
        let mut request = self.provider_request().unwrap_or_default();
        request.model = self.config.model.clone();
        request.system_prompt = Some(system_prompt.to_string());
        request.messages = history.to_vec();
        // The snapshot's message list includes the current input; adapters
        // serialize it directly and never append a second copy (#427).
        request
            .messages
            .push(react::llm::LlmMessage::user(input.clone()));
        request.tool_names = tools.iter().map(|tool| tool.name.clone()).collect();
        request.tools = tools.to_vec();
        request.input = input.clone();
        // Retrieved memory is context, never system policy. Replace any stale
        // retrieval block; other context blocks are added per call by the engine.
        request
            .context_blocks
            .retain(|block| block.source != "retrieved-memory");
        if let Some(block) = memory.and_then(|report| report.block.as_deref()) {
            let provenance = memory
                .map(|report| format!("hits={}", report.hits.len()))
                .unwrap_or_default();
            request.context_blocks.push(
                react::llm::ContextBlock::untrusted("retrieved-memory", block)
                    .with_provenance(provenance),
            );
        }
        // The build's sampling with this turn's skill tune written over it: the
        // descriptor and the request the engine sends must agree.
        let sampling = self.sampling();
        request.temperature = Some(sampling.temperature);
        request.max_tokens = sampling.max_tokens;
        request.reasoning_effort = sampling
            .reasoning_effort
            .as_deref()
            .map(react::llm::ReasoningEffort::from_name);
        request.api_mode = react::llm::ApiMode::from_name(&sampling.api_mode);
        request.dedup_context();
        Some(request)
    }

    /// Ask the configured model to classify one reader message.
    pub async fn classify_intent_with_model(&self, text: &str) -> Option<ActionIntent> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let key = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            text.hash(&mut hasher);
            self.config.model.hash(&mut hasher);
            hasher.finish()
        };
        if let Ok(cache) = intent_cache().lock()
            && let Some(hit) = cache.get(&key)
        {
            return Some(*hit);
        }
        let bounded: String = text.chars().take(2_000).collect();
        let input = Content::text(format!("User message:\n{bounded}"));
        let provider_request = self.auxiliary_provider_request(
            input.clone(),
            self.config.system_prompt.clone(),
            Some(8),
            0.0,
        );
        let request = LlmRequest {
            model: self.config.model.clone(),
            input,
            temperature: Some(0.0),
            max_tokens: Some(8),
            api_mode: react::llm::ApiMode::from_name(&self.config.api_mode),
            provider_request: Some(provider_request),
            ..Default::default()
        };
        let mut transient_attempts = 0u32;
        let response = loop {
            let mut session = AgentSession::new();
            let mut context = AgentReactContext::new("intent-classifier".to_string());
            let attempt = tokio::time::timeout(
                std::time::Duration::from_secs(8),
                self.llm.complete(
                    Some(crate::agent::prompts::INTENT_CLASSIFIER_PROMPT.to_string()),
                    request.clone(),
                    &mut session,
                    &mut context,
                ),
            )
            .await;
            match attempt {
                Ok(Ok(response)) => break response,
                Ok(Err(error)) if transient_attempts < 2 && error.is_retryable() => {
                    transient_attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(
                        200u64 << (transient_attempts - 1),
                    ))
                    .await;
                }
                Err(_) if transient_attempts < 1 => {
                    transient_attempts += 1;
                }
                _ => return None,
            }
        };
        if let Some(usage) = response.usage()
            && let Ok(mut slot) = self.auxiliary_usage.lock()
        {
            slot.prompt_tokens = slot.prompt_tokens.saturating_add(usage.prompt_tokens);
            slot.completion_tokens = slot
                .completion_tokens
                .saturating_add(usage.completion_tokens);
            slot.total_tokens = slot.total_tokens.saturating_add(usage.total_tokens);
            slot.cached_tokens = slot.cached_tokens.saturating_add(usage.cached_tokens);
        }
        let answer = response.text()?.to_lowercase();
        let intent = if answer.contains("conversation") {
            // Ordinary conversation is not a task: keep the turn unrouted so
            // no execution directive follows the reader's greeting (issue #434).
            ActionIntent::Unknown
        } else if answer.contains("action") {
            ActionIntent::Action
        } else if answer.contains("explanation") || answer.contains("explain") {
            ActionIntent::Explanation
        } else {
            return None;
        };
        if let Ok(mut cache) = intent_cache().lock() {
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(key, intent);
        }
        Some(intent)
    }

    /// Drain the usage of auxiliary requests this agent made on the host's
    /// behalf (the model-assisted intent classifier).
    pub fn take_auxiliary_usage(&self) -> Option<react::telemetry::TokenUsage> {
        let mut slot = self.auxiliary_usage.lock().ok()?;
        if slot.total_tokens == 0 && slot.prompt_tokens == 0 && slot.completion_tokens == 0 {
            return None;
        }
        let usage = slot.clone();
        *slot = react::telemetry::TokenUsage::default();
        Some(usage)
    }
    /// Install a host hook that preserves results cut by the model cap.
    #[must_use]
    pub fn with_tool_spill(mut self, spill: Arc<dyn react::engine::ToolSpill>) -> Self {
        self.tool_spill = Some(spill);
        self
    }

    /// Install a host hook that keeps the full result the model was not sent.
    #[must_use]
    pub fn with_tool_result_sink(mut self, sink: Arc<dyn react::engine::ToolResultSink>) -> Self {
        self.tool_result_sink = Some(sink);
        self
    }

    /// Set the send-side history ceiling for mid-turn compaction.
    #[must_use]
    pub fn with_context_budget(mut self, tokens: usize) -> Self {
        self.context_budget = tokens;
        self
    }

    /// The send-side history ceiling this agent applies mid-turn; 0 is off.
    pub fn context_budget(&self) -> usize {
        self.context_budget
    }

    /// Give one tool its own result cap, in bytes, instead of the generic one.
    pub fn set_tool_output_cap(&mut self, tool: impl Into<String>, bytes: usize) {
        if bytes > 0 {
            self.tool_output_caps.insert(tool.into(), bytes);
            self.engine_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
        }
    }

    /// Every per-tool result cap this agent carries, by tool name.
    pub fn tool_output_caps(&self) -> Vec<(String, usize)> {
        self.tool_output_caps
            .iter()
            .map(|(tool, bytes)| (tool.clone(), *bytes))
            .collect()
    }

    /// The result cap that applies to one tool: its override, else the generic
    /// cap (0 means the engine default).
    pub fn tool_output_cap_for(&self, tool: &str) -> usize {
        self.tool_output_caps
            .get(tool)
            .copied()
            .unwrap_or(self.config.tool_output_cap)
    }

    /// Cap the tool definitions one request's initial array carries.
    #[must_use]
    pub fn with_tool_schema_budget(mut self, bytes: usize) -> Self {
        self.tool_schema_budget = bytes;
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        self
    }

    /// The initial-schema ceiling this agent applies; 0 means the framework
    /// default.
    pub fn tool_schema_budget(&self) -> usize {
        self.tool_schema_budget
    }

    /// Never withhold `name` to fit the schema budget.
    pub fn require_tool(&mut self, name: impl Into<String>) {
        let name = name.into();
        if self.required_tools.iter().any(|required| required == &name) {
            return;
        }
        self.required_tools.push(name);
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
    }

    /// The names the byte budget must never withhold.
    pub fn required_tools(&self) -> &[String] {
        &self.required_tools
    }

    /// Set the bus for tool event publishing.
    pub fn with_bus(mut self, bus: Bus) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Attach a [`MemoryStore`] the agent recalls from on every run.
    #[must_use]
    pub fn with_memory(mut self, memory: Arc<dyn MemoryStore>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// The attached memory store, if any.
    #[must_use]
    pub fn memory(&self) -> Option<&Arc<dyn MemoryStore>> {
        self.memory.as_ref()
    }

    /// Set how many memories a run recalls, defaulting to
    /// [`DEFAULT_MEMORY_RECALL_LIMIT`].
    pub fn set_memory_recall_limit(&mut self, limit: usize) {
        self.memory_recall_limit = limit;
    }

    /// Restrict recall to items whose metadata matches `filter`.
    pub fn set_memory_filter(&mut self, filter: Option<MetadataFilter>) {
        self.memory_filter = filter;
    }

    /// Bound one recall by estimated tokens (issue #345), in addition to the
    /// item limit. `None` removes the budget.
    pub fn set_memory_token_budget(&mut self, budget: Option<usize>) {
        self.memory_token_budget = budget;
    }

    /// Enable or disable automatic remembering of completed exchanges.
    pub fn set_auto_remember(&mut self, enabled: bool) {
        self.auto_remember = enabled;
    }

    /// Whether completed exchanges are remembered automatically.
    #[must_use]
    pub fn auto_remember(&self) -> bool {
        self.auto_remember
    }

    /// The shared working-plan store; tool calls and host reads observe the
    /// same plan.
    #[must_use]
    pub fn plan(&self) -> PlanStore {
        self.plan.clone()
    }

    /// Snapshot of the current working-plan items, in order.
    #[must_use]
    pub fn plan_items(&self) -> Vec<PlanItem> {
        self.plan.items()
    }

    /// Replace the working plan; hosts use this to restore a persisted plan
    /// (an empty list clears it).
    pub fn set_plan(&self, items: Vec<PlanItem>) {
        self.plan.replace(items);
    }

    /// Queue one message for the RUNNING turn's next step, tagged with a host
    /// ticket.
    pub fn steer(&self, content: impl Into<Content>, ticket: u64) -> bool {
        self.steers.push(SteerMessage {
            content: content.into(),
            ticket,
        })
    }

    /// The mailbox this agent's running turn drains.
    #[must_use]
    pub fn steers(&self) -> &Arc<SteerMailbox> {
        &self.steers
    }

    /// Take back every message no step ever took, oldest first.
    pub fn take_undelivered_steers(&self) -> Vec<u64> {
        self.steers.withdraw()
    }

    /// Install the callback told each ticket as the running turn takes it.
    pub fn on_steered<F>(&self, sink: F)
    where
        F: Fn(u64) + Send + Sync + 'static,
    {
        self.steers.set_sink(Some(Arc::new(sink)));
    }

    /// Store one completed exchange when auto-remember is on.
    async fn remember_exchange(&self, prompt: &str, reply: &str) {
        if !self.auto_remember || prompt.trim().is_empty() || reply.trim().is_empty() {
            return;
        }
        let note = format!(
            "User: {}\nAssistant: {}",
            prompt.trim(),
            reply.chars().take(4000).collect::<String>()
        );
        let _ = self.remember(note).await;
    }

    /// Store `content` in the attached memory and return the new item.
    pub async fn remember(&self, content: impl Into<String>) -> Option<MemoryItem> {
        self.remember_with(content, None).await
    }

    /// Store `content` with `metadata` in the attached memory.
    pub async fn remember_with(
        &self,
        content: impl Into<String>,
        metadata: Option<serde_json::Value>,
    ) -> Option<MemoryItem> {
        match self.try_remember(content, metadata).await {
            Ok(item) => item,
            Err(error) => {
                log::error!("memory: remember was not committed: {error}");
                None
            }
        }
    }

    /// Store `content` with the durable-commit guarantee (issue #342).
    pub async fn try_remember(
        &self,
        content: impl Into<String>,
        metadata: Option<serde_json::Value>,
    ) -> Result<Option<MemoryItem>, crate::memory::MemoryError> {
        let Some(memory) = self.memory.as_ref() else {
            return Ok(None);
        };
        let item = memory.try_add(content.into(), metadata).await?;
        self.invalidate_system_prompt_cache();
        Ok(Some(item))
    }

    /// Drop the cached system prompt: a memory change alters the recalled
    /// context the next assembly must carry.
    fn invalidate_system_prompt_cache(&self) {
        if let Ok(mut cache) = self.system_prompt_cache.lock() {
            *cache = None;
        }
    }

    /// Remove the memory item with `id`, returning whether it existed.
    pub async fn forget(&self, id: &str) -> bool {
        let removed = match self.memory.as_ref() {
            Some(memory) => memory.remove(id).await,
            None => false,
        };
        if removed {
            self.invalidate_system_prompt_cache();
        }
        removed
    }

    /// Clear the attached memory, returning whether anything was removed.
    pub async fn forget_all(&self) -> bool {
        match self.memory.as_ref() {
            Some(memory) => {
                let had_items = !memory.is_empty().await;
                memory.clear().await;
                if had_items {
                    self.invalidate_system_prompt_cache();
                }
                had_items
            }
            None => false,
        }
    }

    /// Items the attached memory recalls for `query`, honouring the
    /// configured recall limit and metadata filter.
    pub async fn recall(&self, query: &str) -> Vec<MemoryItem> {
        match self.memory.as_ref() {
            Some(memory) if self.memory_recall_limit > 0 => {
                memory
                    .search_filtered(query, self.memory_recall_limit, self.memory_filter.as_ref())
                    .await
            }
            _ => Vec::new(),
        }
    }

    /// Recall memories relevant to `query`, formatted as a block to
    /// append to the system prompt.
    pub async fn recalled_context(&self, query: &str) -> Option<String> {
        let memory = self.memory.as_ref()?;
        if self.memory_recall_limit == 0 || query.trim().is_empty() {
            return None;
        }
        let hits = memory
            .search_filtered(query, self.memory_recall_limit, self.memory_filter.as_ref())
            .await;
        if hits.is_empty() {
            return None;
        }
        let mut block = String::from("Relevant memory:");
        for item in &hits {
            block.push_str("\n- ");
            block.push_str(item.content.trim());
        }
        Some(block)
    }

    /// The typed hybrid recall account for `query` (issues #345, #346).
    pub async fn recall_report(&self, query: &str) -> MemoryRecallReport {
        let Some(memory) = self.memory.as_ref() else {
            return MemoryRecallReport {
                skip: Some("no memory attached".to_string()),
                ..Default::default()
            };
        };
        if self.memory_recall_limit == 0 {
            return MemoryRecallReport {
                skip: Some("recall limit is zero".to_string()),
                ..Default::default()
            };
        }
        if query.trim().is_empty() {
            return MemoryRecallReport {
                skip: Some("no usable text query".to_string()),
                ..Default::default()
            };
        }
        let request = crate::memory::RecallRequest {
            limit: self.memory_recall_limit,
            token_budget: self.memory_token_budget,
            filter: self.memory_filter.clone(),
            ..Default::default()
        };
        let outcome = memory.recall(query, &request).await;
        if outcome.hits.is_empty() {
            return MemoryRecallReport {
                skip: Some(
                    outcome
                        .skip
                        .unwrap_or_else(|| "no matching items".to_string()),
                ),
                truncated: outcome.truncated,
                ..Default::default()
            };
        }
        let mut block = String::from("Relevant memory:");
        for hit in &outcome.hits {
            block.push_str("\n- ");
            block.push_str(hit.item.content.trim());
        }
        let token_estimate = crate::agent::context::estimate_tokens(&block);
        MemoryRecallReport {
            hits: outcome.hits,
            block: Some(block),
            skip: None,
            token_estimate,
            truncated: outcome.truncated,
        }
    }

    /// Get the config.
    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// Append a section to the system prompt sent on every turn.
    pub fn append_system_prompt(&mut self, section: &str) {
        let section = section.trim();
        if section.is_empty() {
            return;
        }
        if !self.config.system_prompt.is_empty() {
            self.config.system_prompt.push_str("\n\n");
        }
        self.config.system_prompt.push_str(section);
    }

    /// Remove one exact section previously appended to the system prompt.
    /// This is used by extension contribution leases.
    pub fn remove_system_prompt_section(&mut self, section: &str) -> bool {
        let section = section.trim();
        if section.is_empty() {
            return false;
        }
        let prompt = &self.config.system_prompt;
        let Some(start) = prompt.find(section) else {
            return false;
        };
        let end = start + section.len();
        let before = &prompt[..start];
        let after = &prompt[end..];
        if !before.is_empty() && !before.ends_with("\n\n") {
            return false;
        }
        if !after.is_empty() && !after.starts_with("\n\n") {
            return false;
        }
        let (remove_start, remove_end) = if before.is_empty() {
            (start, end + if after.starts_with("\n\n") { 2 } else { 0 })
        } else {
            (start - 2, end)
        };
        self.config
            .system_prompt
            .replace_range(remove_start..remove_end, "");
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        true
    }

    /// Get tool registry.
    pub fn registry(&self) -> Option<&Arc<ToolRegistry>> {
        self.registry.as_ref()
    }

    /// The mutable extension-tool overlay.
    pub fn live_tools(&self) -> &Arc<std::sync::RwLock<ToolRegistry>> {
        &self.live_tools
    }

    /// Advertise skills as a catalogue instead of searching them.
    #[must_use]
    pub fn with_skill_catalogue(mut self, catalogue: bool) -> Self {
        self.skill_catalogue = catalogue;
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        self
    }

    /// Whether skills are searched on demand rather than catalogued.
    pub fn skill_catalogue(&self) -> bool {
        self.skill_catalogue
    }

    /// Whether this build searches skills: catalogue off and at least one
    /// model-invocable skill to find.
    pub(super) fn skill_search(&self) -> bool {
        !self.skill_catalogue && !self.model_skills().is_empty()
    }

    /// Keep a registered tool out of the advertised array.
    #[must_use]
    pub fn defer_tool(mut self, name: impl Into<String>) -> Self {
        self.deferred_tools.push(name.into());
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        self
    }

    /// Keep every tool whose name starts with `prefix` out of the array.
    #[must_use]
    pub fn defer_tool_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.deferred_prefixes.push(prefix.into());
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        self
    }

    /// Whether this name is withheld from the advertised array by name or
    /// prefix.
    pub fn is_deferred_tool(&self, name: &str) -> bool {
        self.deferred_tools.iter().any(|exact| exact == name)
            || self
                .deferred_prefixes
                .iter()
                .any(|prefix| name.starts_with(prefix.as_str()))
    }

    /// Whether the POLICY withholds any registered tool: a tool that marks
    /// itself deferred, an MCP tool, or a name this agent was told to defer.
    fn has_policy_withheld_tools(&self) -> bool {
        if !self.deferred_tools.is_empty() || !self.deferred_prefixes.is_empty() {
            return true;
        }
        if let Some(registry) = self.registry.as_deref() {
            let sync = registry.iter().any(|(name, tool)| {
                tool.deferred() || registry.is_mcp_tool(name) || self.is_deferred_tool(name)
            });
            if sync {
                return true;
            }
            if registry.async_tool_names().iter().any(|name| {
                registry.is_mcp_tool(name)
                    || self.is_deferred_tool(name)
                    || registry.get_async(name).is_some_and(|tool| tool.deferred())
            }) {
                return true;
            }
        }
        match self.live_tools.read() {
            Ok(live) => {
                if live.iter().any(|(name, tool)| {
                    tool.deferred() || live.is_mcp_tool(name) || self.is_deferred_tool(name)
                }) {
                    return true;
                }
                live.async_tool_names().iter().any(|name| {
                    live.is_mcp_tool(name)
                        || self.is_deferred_tool(name)
                        || live.get_async(name).is_some_and(|tool| tool.deferred())
                })
            }
            Err(_) => false,
        }
    }

    /// The names the policy withholds from the advertised array.
    fn policy_withheld_names(&self) -> HashSet<String> {
        let mut names: HashSet<String> = HashSet::new();
        {
            let mut take = |registry: &ToolRegistry| {
                for (name, tool) in registry.iter() {
                    if tool.deferred() || registry.is_mcp_tool(name) || self.is_deferred_tool(name)
                    {
                        names.insert(name.clone());
                    }
                }
                for name in registry.async_tool_names() {
                    let withheld = registry.is_mcp_tool(&name)
                        || self.is_deferred_tool(&name)
                        || registry
                            .get_async(&name)
                            .is_some_and(|tool| tool.deferred());
                    if withheld {
                        names.insert(name);
                    }
                }
            };
            if let Some(registry) = self.registry.as_deref() {
                take(registry);
            }
            if let Ok(live) = self.live_tools.read() {
                take(&live);
            }
        }
        names
    }

    /// Whether anything is withheld from the advertised array, by policy or by
    /// the byte budget.
    pub fn has_deferred_tools(&self) -> bool {
        self.initial_tool_scope.is_some()
            || self.has_policy_withheld_tools()
            || self.tool_admission().has_withheld()
    }

    /// The admission policy the initial array is derived under.
    fn admission_policy(&self, search: bool) -> react::tool::admission::AdmissionPolicy {
        let budget = if self.tool_schema_budget == 0 {
            react::engine::DEFAULT_SCHEMA_BUDGET
        } else {
            self.tool_schema_budget
        };
        let mut policy = react::tool::admission::AdmissionPolicy::new(
            budget,
            react::engine::DEFAULT_PER_TOOL_BUDGET,
        );
        for name in &self.required_tools {
            policy.required.insert(name.clone());
        }
        if search {
            policy.required.insert(discovery::FIND_TOOL.to_string());
        }
        policy
    }

    fn scope_candidates_from(
        &self,
        all_tools: &[react::llm::LlmTool],
        withheld: &HashSet<String>,
    ) -> (
        Vec<react::llm::LlmTool>,
        Vec<react::tool::admission::WithheldTool>,
    ) {
        let aged = self.aged_tool_names();
        let mut aged_withheld: Vec<react::tool::admission::WithheldTool> = Vec::new();
        let tools: Vec<react::llm::LlmTool> = all_tools
            .iter()
            .filter(|tool| {
                if withheld.contains(&tool.name) || self.is_deferred_tool(&tool.name) {
                    return false;
                }
                if !aged.contains(&tool.name) {
                    return true;
                }
                if self.required_tools.iter().any(|name| name == &tool.name) {
                    return true;
                }
                aged_withheld.push(react::tool::admission::WithheldTool {
                    name: tool.name.clone(),
                    bytes: tool.schema_bytes(),
                    reason: react::tool::admission::WithheldReason::Aged,
                });
                false
            })
            .cloned()
            .collect();
        // An explicit host scope applies even before intent classification.
        // Required tools must survive both scoping and the later byte budget.
        let (tools, mut scoped_withheld) = match self.initial_tool_scope.as_ref() {
            Some(scope) => {
                let mut scope = scope.clone();
                scope.core.extend(self.required_tools.iter().cloned());
                react::tool::admission::split_for_intent(self.action_intent(), tools, &scope)
            }
            None => (tools, Vec::new()),
        };
        scoped_withheld.append(&mut aged_withheld);
        scoped_withheld.sort_by(|left, right| left.name.cmp(&right.name));
        (tools, scoped_withheld)
    }

    /// Names whose definitions left the request because the conversation
    /// stopped using them (issue #465).
    fn aged_tool_names(&self) -> BTreeSet<String> {
        if let Ok(memo) = self.aged_tools.lock()
            && let Some(aged) = memo.as_ref()
        {
            return aged.clone();
        }
        let Ok(session) = self.session.try_lock() else {
            return BTreeSet::new();
        };
        let aged = match react::engine::mid_turn_ceiling(self.context_budget) {
            Some(ceiling)
                if react::llm::ReactSession::estimate_tokens(&*session)
                    .is_some_and(|tokens| tokens >= ceiling) =>
            {
                react::tool::admission::aged_by_idleness(
                    session.messages(),
                    react::tool::admission::AGED_TOOL_IDLE_TURNS,
                )
            }
            _ => BTreeSet::new(),
        };
        if let Ok(mut memo) = self.aged_tools.lock() {
            *memo = Some(aged.clone());
        }
        aged
    }

    /// Admit the initial array under this agent's schema budget.
    fn admit_model_tools(&self) -> react::tool::admission::Admission {
        let all_tools = self.all_tools();
        let withheld = self.policy_withheld_names();
        self.admit_model_tools_from(&all_tools, &withheld)
    }

    fn admit_model_tools_from(
        &self,
        all_tools: &[react::llm::LlmTool],
        withheld: &HashSet<String>,
    ) -> react::tool::admission::Admission {
        let (mut candidates, mut intent_withheld) = self.scope_candidates_from(all_tools, withheld);
        // Discovery is always available: core definitions stay in the array,
        // specialists remain reachable through find_tool even when nothing is
        // currently withheld.
        let policy = self.admission_policy(true);
        candidates.push(discovery::find_tool_definition());
        let mut admission = react::tool::admission::admit(candidates, &policy);
        admission.withheld.append(&mut intent_withheld);
        admission
            .withheld
            .sort_by(|left, right| left.name.cmp(&right.name));
        admission
    }

    /// The current admission decision for the initial tool array.
    pub fn tool_admission(&self) -> react::tool::admission::Admission {
        let admission = self.admit_model_tools();
        if let Ok(mut set) = self.schema_withheld.write() {
            *set = admission.withheld_set();
        }
        admission
    }

    /// Every registered tool, whether or not the request advertises it.
    pub fn all_tools(&self) -> Vec<react::llm::LlmTool> {
        let mut tools: Vec<react::llm::LlmTool> = Vec::new();
        if let Some(ref registry) = self.registry {
            for (name, tool) in registry.iter() {
                tools.push(react::llm::LlmTool::function(
                    name.clone(),
                    tool.description(),
                    tool.json_schema(),
                ));
            }
            for name in registry.async_tool_names() {
                if let Some(async_tool) = registry.get_async(&name) {
                    tools.push(react::llm::LlmTool::function(
                        async_tool.name(),
                        async_tool.description(),
                        async_tool.json_schema(),
                    ));
                }
            }
        }
        if let Ok(live) = self.live_tools.read() {
            for (name, tool) in live.iter() {
                tools.push(react::llm::LlmTool::function(
                    name.clone(),
                    tool.description(),
                    tool.json_schema(),
                ));
            }
            for name in live.async_tool_names() {
                if let Some(async_tool) = live.get_async(&name) {
                    tools.push(react::llm::LlmTool::function(
                        async_tool.name(),
                        async_tool.description(),
                        async_tool.json_schema(),
                    ));
                }
            }
        }
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools.dedup_by(|a, b| a.name == b.name);
        tools
    }

    /// The tool array this agent offers the model.
    pub fn model_tools(&self) -> Vec<react::llm::LlmTool> {
        self.tool_admission().tools
    }

    /// Every tool the current Runtime/Workspace Capability View admits,
    /// including definitions the initial array withholds.
    pub fn capability_tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        if let Some(ref registry) = self.registry {
            names.extend(registry.list());
        }
        if let Ok(live) = self.live_tools.read() {
            names.extend(live.list());
        }
        names.sort();
        names.dedup();
        names
    }

    /// Register an extension tool without requiring a mutable Agent.
    pub fn add_live_tool(&self, tool: Arc<dyn Tool>) -> Result<(), crate::ToolError> {
        self.live_tools
            .write()
            .expect("live tool registry")
            .register(tool)?;
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        Ok(())
    }

    /// Register an async extension tool without requiring a mutable Agent.
    pub fn add_live_async_tool(
        &self,
        tool: Arc<dyn react::tool::registry::AsyncTool>,
    ) -> Result<(), crate::ToolError> {
        self.live_tools
            .write()
            .expect("live tool registry")
            .register_async(tool)?;
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        Ok(())
    }

    /// Remove async extension tools without requiring a mutable Agent.
    pub fn remove_live_async_tools(&self, names: &[String]) -> usize {
        let mut live = self.live_tools.write().expect("live tool registry");
        let removed = names.iter().filter(|name| live.remove_async(name)).count();
        if removed > 0 {
            self.engine_cache.lock().unwrap().take();
            self.context_cache.lock().unwrap().take();
        }
        removed
    }

    /// Append one live extension prompt fragment.
    pub fn add_live_prompt_section(&self, section: impl Into<String>) {
        self.live_prompts
            .write()
            .expect("live prompt registry")
            .push(section.into());
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
    }

    /// Remove one live extension prompt fragment.
    pub fn remove_live_prompt_section(&self, section: &str) -> bool {
        let mut prompts = self.live_prompts.write().expect("live prompt registry");
        let before = prompts.len();
        prompts.retain(|prompt| prompt != section);
        let removed = prompts.len() != before;
        drop(prompts);
        if removed {
            self.engine_cache.lock().unwrap().take();
            self.context_cache.lock().unwrap().take();
        }
        removed
    }

    /// Register one task-scoped extension prompt contribution.
    pub fn add_conditional_prompt(&self, prompt: ConditionalPrompt) {
        let mut prompts = self
            .conditional_prompts
            .write()
            .expect("conditional prompt registry");
        if let Some(existing) = prompts.iter_mut().find(|existing| {
            existing.owner == prompt.owner
                && existing.id == prompt.id
                && existing.kind == prompt.kind
        }) {
            *existing = prompt;
        } else {
            prompts.push(prompt);
        }
    }

    /// Remove one owner's contributions by id; returns how many left.
    pub fn remove_conditional_prompts(&self, owner: &str, ids: &[String]) -> usize {
        let mut prompts = self
            .conditional_prompts
            .write()
            .expect("conditional prompt registry");
        let before = prompts.len();
        prompts.retain(|prompt| prompt.owner != owner || !ids.iter().any(|id| id == &prompt.id));
        before - prompts.len()
    }

    /// Remove every contribution owned by an extension; returns how many left.
    pub fn clear_conditional_prompts(&self, owner: &str) -> usize {
        let mut prompts = self
            .conditional_prompts
            .write()
            .expect("conditional prompt registry");
        let before = prompts.len();
        prompts.retain(|prompt| prompt.owner != owner);
        before - prompts.len()
    }

    /// Snapshot the task-scoped contributions. The host selects from this list
    /// at request assembly; the agent never injects them on its own.
    pub fn conditional_prompts(&self) -> Vec<ConditionalPrompt> {
        self.conditional_prompts
            .read()
            .map(|prompts| prompts.clone())
            .unwrap_or_default()
    }

    /// Register one live extension skill.
    pub fn add_live_skill(&self, skill: crate::skills::SkillContent) {
        self.live_skills
            .write()
            .expect("live skill registry")
            .push(skill);
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
    }

    /// Remove live skills whose directory matches one of the paths.
    pub fn remove_live_skills_by_paths(&self, paths: &[std::path::PathBuf]) -> usize {
        let mut skills = self.live_skills.write().expect("live skill registry");
        let before = skills.len();
        skills.retain(|skill| !paths.iter().any(|path| path == &skill.skill_dir));
        let removed = before - skills.len();
        drop(skills);
        if removed > 0 {
            self.engine_cache.lock().unwrap().take();
            self.context_cache.lock().unwrap().take();
        }
        removed
    }

    /// Remove skills by name from the whole set: the build's own list and the
    /// live overlay.
    pub fn remove_skills_by_names(&mut self, names: &[String]) -> usize {
        if names.is_empty() {
            return 0;
        }
        let before = self.skills.len();
        self.skills
            .retain(|skill| !names.iter().any(|name| name == &skill.metadata.name));
        let mut removed = before - self.skills.len();
        {
            let mut live = self.live_skills.write().expect("live skill registry");
            let before = live.len();
            live.retain(|skill| !names.iter().any(|name| name == &skill.metadata.name));
            removed += before - live.len();
        }
        if removed > 0 {
            self.engine_cache.lock().unwrap().take();
            self.context_cache.lock().unwrap().take();
        }
        removed
    }

    /// Load skills from a directory into the live overlay.
    pub fn add_live_skills_from_dir(
        &self,
        dir: std::path::PathBuf,
    ) -> Result<usize, crate::skills::SkillError> {
        use crate::skills::SkillLoader;
        let mut loader = SkillLoader::new(dir);
        let metas = loader.discover().map_err(crate::skills::SkillError::Io)?;
        let mut added = 0;
        for meta in metas {
            if let Some(content) = loader.load(&meta.name) {
                self.add_live_skill(content);
                added += 1;
            }
        }
        Ok(added)
    }

    /// Paths owned by the live skill overlay.
    pub fn live_skill_paths(&self) -> Vec<std::path::PathBuf> {
        self.live_skills
            .read()
            .map(|skills| skills.iter().map(|skill| skill.skill_dir.clone()).collect())
            .unwrap_or_default()
    }

    /// Every skill in the live overlay, in registration order.
    pub fn live_skills(&self) -> Vec<crate::skills::SkillContent> {
        self.live_skills
            .read()
            .map(|skills| skills.clone())
            .unwrap_or_default()
    }

    /// Base skills plus the live extension overlay.
    pub fn all_skills(&self) -> Vec<crate::skills::SkillContent> {
        let mut skills = self.skills.clone();
        if let Ok(live) = self.live_skills.read() {
            skills.extend(live.iter().cloned());
        }
        skills
    }

    /// The skill catalogue this agent offers the model.
    pub fn model_skills(&self) -> Vec<react::llm::Skill> {
        let mut skills: Vec<react::llm::Skill> = self
            .all_skills()
            .iter()
            .filter(|skill| !skill.metadata.user_only)
            .map(|skill| react::llm::Skill {
                category: skill.metadata.category.as_str().to_string(),
                name: skill.metadata.name.clone(),
                description: skill.metadata.description.clone(),
            })
            .collect();
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        skills.dedup_by(|a, b| a.name == b.name);
        skills
    }

    /// Get hooks registry for external registration.
    pub fn hooks(&self) -> &HookRegistry {
        &self.hooks
    }

    /// Borrow the plugin registry.
    pub fn plugins(&self) -> &PluginRegistry {
        &self.plugins
    }

    /// Append a message and fire the `OnMessage` hook.
    pub fn add_message(&mut self, message: react::llm::LlmMessage) {
        self.session.lock().unwrap().push(message);
        self.hooks
            .trigger_all_blocking(HookEvent::OnMessage, HookContext::new(&self.config.name));
    }

    /// Snapshot the session as an [`AgentState`].
    pub fn session_state(&self) -> AgentState {
        let session = self.session.lock().unwrap();
        AgentState {
            agent_id: self.config.name.clone(),
            message_log: session.messages().to_vec(),
            context: session.session_context(),
            metadata: crate::session::SessionMetadata {
                created_at: 0,
                updated_at: 0,
                message_count: session.len(),
            },
        }
    }

    /// Whether the configured vendor needs earlier turns' reasoning replayed.
    pub fn replays_reasoning_across_turns(&self) -> bool {
        self.llm.replays_reasoning_across_turns(&self.config.model)
    }

    /// Lock and borrow the session.
    pub fn session(&self) -> std::sync::MutexGuard<'_, AgentSession> {
        self.session.lock().unwrap()
    }

    /// Lock and mutably borrow the session.
    pub fn session_mut(&mut self) -> std::sync::MutexGuard<'_, AgentSession> {
        self.session.lock().unwrap()
    }

    /// Snapshot the collected call metrics.
    pub fn metrics(&self) -> crate::metrics::CallMetrics {
        self.metrics.snapshot()
    }

    /// Record one streaming LLM call and its timings and tokens.
    pub fn record_stream_call(
        &self,
        wall_time: std::time::Duration,
        engine_time: std::time::Duration,
        resilience_time: std::time::Duration,
        input_tokens: u64,
        output_tokens: u64,
    ) {
        self.metrics.record_call(
            wall_time,
            engine_time,
            resilience_time,
            input_tokens,
            output_tokens,
        );
    }

    /// Record one failed LLM call.
    pub fn record_llm_error(&self) {
        self.metrics.record_llm_error();
    }

    /// Record several tool invocations and their combined duration.
    pub fn record_tool_calls(&self, count: u64, time: std::time::Duration) {
        self.metrics.record_tool_calls(count, time);
    }

    /// Token usage from the most recent stream, if any.
    pub fn last_token_usage(&self) -> Option<(u64, u64)> {
        *self.last_stream_tokens.lock().unwrap()
    }

    /// Prompt tokens the provider served from its cache in the most recent
    /// stream, if the provider reported the breakdown at all.
    pub fn last_stream_cache_tokens(&self) -> Option<u64> {
        *self.last_stream_cache_tokens.lock().unwrap()
    }

    /// Number of tool calls seen in the most recent stream.
    pub fn last_stream_tool_calls(&self) -> u64 {
        *self.last_stream_tool_calls.lock().unwrap()
    }

    /// Tool execution time recorded by the most recent stream.
    pub fn last_stream_tool_time(&self) -> std::time::Duration {
        *self.last_stream_tool_time.lock().unwrap()
    }

    /// Number of tool invocations recorded by the ReAct engine.
    pub fn tool_invocation_count(&self) -> u64 {
        let cache = self.engine_cache.lock().unwrap();
        cache.as_ref().map(|e| e.tool_call_count()).unwrap_or(0)
    }

    /// Zero the collected metrics.
    pub fn reset_metrics(&self) {
        self.metrics.reset()
    }

    /// Write the session to `path`.
    pub fn save_session(&self, path: &str) -> Result<(), AgentError> {
        self.session
            .lock()
            .unwrap()
            .save(path)
            .map_err(|e| AgentError::Session(e.to_string()))
    }

    /// Load the session from `path`.
    pub fn restore_session(&mut self, path: &str) -> Result<(), AgentError> {
        self.session
            .lock()
            .unwrap()
            .restore(path)
            .map_err(|e| AgentError::Session(e.to_string()))
    }

    /// Add a tool that calls another agent via bus Caller.
    pub fn add_remote_agent_tool(
        &mut self,
        tool_name: impl Into<String>,
        endpoint: impl Into<String>,
        session: Arc<bus::Session>,
    ) -> Result<(), crate::ToolError> {
        let tool = Arc::new(crate::bus::AgentCallerTool::new(
            tool_name, endpoint, session,
        ));
        self.try_add_tool(tool)
    }

    /// Create a typed RPC client for another agent endpoint.
    pub fn rpc_client(
        &self,
        endpoint: impl Into<String>,
        session: Arc<bus::Session>,
    ) -> crate::bus::AgentRpcClient {
        crate::bus::AgentRpcClient::new(endpoint, session)
    }

    /// Expose this agent as a bus callable endpoint for agent-to-agent calls.
    pub fn as_callable_server(
        &self,
        endpoint: impl Into<String>,
        session: Arc<bus::Session>,
    ) -> crate::bus::AgentCallableServer {
        crate::bus::AgentCallableServer::new(endpoint, session, Arc::new(self.clone()))
    }

    /// Register a tool.
    pub fn add_tool(&mut self, tool: Arc<dyn Tool>) {
        if let Err(e) = self.try_add_tool(tool) {
            warn!("Failed to register tool: {}", e);
        }
    }

    /// Register a plugin.
    pub fn add_plugin(&mut self, plugin: Arc<dyn AgentPlugin>) {
        self.plugins.register_blocking(plugin);
    }

    /// Install every contribution a loaded extension registry declares.
    pub fn apply_extensions(
        &mut self,
        extensions: &crate::extensions::ExtensionRegistry,
    ) -> Result<crate::extensions::AppliedExtensions, crate::extensions::ExtensionError> {
        extensions.apply_to_agent(self)
    }

    /// Register a hook for `event`.
    pub fn add_hook(&mut self, event: HookEvent, hook: Arc<dyn AgentHook>) {
        self.hooks.register_blocking(event, hook);
    }

    /// Clear runtime extensions (tools, hooks, plugins).
    /// Useful for host-language bindings to release callback resources promptly.
    pub fn clear_runtime_extensions(&mut self) {
        self.registry = Some(Arc::new(ToolRegistry::new()));
        self.hooks.clear_all_blocking();
        self.plugins.clear_blocking();
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
    }

    /// Discard the cached ReAct engine, signalling it to stop.
    pub fn stop(&self) {
        let cached_engine = {
            let mut cache = self.engine_cache.lock().unwrap();
            cache.take()
        };

        if let Some(mut e) = cached_engine {
            e.stop();
        }
    }

    /// Mark a tool name as an MCP-registered tool.
    pub fn mark_mcp_tool(&mut self, name: &str) {
        if let Some(ref mut reg) = self.registry {
            Arc::make_mut(reg).mark_mcp_tool(name);
        }
    }

    /// Register a tool and return explicit error on failure.
    pub fn try_add_tool(&mut self, tool: Arc<dyn Tool>) -> Result<(), crate::ToolError> {
        if let Some(ref mut reg) = self.registry {
            Arc::make_mut(reg).register(tool)?;
        } else {
            let mut reg = ToolRegistry::new();
            reg.register(tool)?;
            self.registry = Some(Arc::new(reg));
        }
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        Ok(())
    }

    /// Replace the tool registry in one step.
    pub fn set_registry(&mut self, registry: ToolRegistry) {
        let registry = Arc::new(registry);
        if let Ok(mut view) = self.registry_view.write() {
            *view = Some(Arc::clone(&registry));
        }
        self.registry = Some(registry);
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
    }

    /// Register an async tool and return explicit error on failure.
    pub fn try_add_async_tool(
        &mut self,
        tool: Arc<dyn react::tool::registry::AsyncTool>,
    ) -> Result<(), crate::ToolError> {
        if let Some(ref mut reg) = self.registry {
            Arc::make_mut(reg).register_async(tool)?;
        } else {
            let mut reg = ToolRegistry::new();
            reg.register_async(tool)?;
            self.registry = Some(Arc::new(reg));
        }
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        Ok(())
    }

    /// Remove asynchronous tools by their registered names.
    pub fn remove_async_tools(&mut self, names: &[String]) -> usize {
        let Some(registry) = self.registry.as_mut() else {
            return 0;
        };
        let registry = Arc::make_mut(registry);
        let removed = names
            .iter()
            .filter(|name| registry.remove_async(name))
            .count();
        if removed > 0 {
            self.engine_cache.lock().unwrap().take();
            self.context_cache.lock().unwrap().take();
        }
        removed
    }

    /// Get skills schemas for LLM.
    pub fn get_skills_schemas(&self) -> Vec<serde_json::Value> {
        self.all_skills()
            .iter()
            .map(|skill| {
                serde_json::json!({
                    "name": skill.metadata.name,
                    "description": skill.metadata.description,
                    "category": skill.metadata.category.as_str(),
                    "tags": skill.metadata.tags
                })
            })
            .collect()
    }

    /// Get skills content (including instructions) for LLM system prompt.
    pub fn get_skills_content(&self) -> Vec<(&str, &str)> {
        self.skills
            .iter()
            .map(|skill| (skill.metadata.name.as_str(), skill.instructions.as_str()))
            .collect()
    }

    /// Take this agent's structured Skill runtime events.
    pub fn drain_skill_events(&self) -> Vec<crate::skills::SkillEvent> {
        self.skill_runtime
            .lock()
            .map(|mut runtime| runtime.drain_events())
            .unwrap_or_default()
    }

    /// Skills active for the current turn, in composition order.
    pub fn active_skills(&self) -> Vec<String> {
        self.skill_runtime
            .lock()
            .map(|runtime| runtime.active("session"))
            .unwrap_or_default()
    }

    /// The registered skill with this name, if one is registered.
    pub fn skill(&self, name: &str) -> Option<crate::skills::SkillContent> {
        if let Some(skill) = self.skills.iter().find(|skill| skill.metadata.name == name) {
            return Some(skill.clone());
        }
        self.live_skills.read().ok().and_then(|live| {
            live.iter()
                .find(|skill| skill.metadata.name == name)
                .cloned()
        })
    }

    /// Every skill registered at build time, in registration order.
    pub fn skills(&self) -> &[crate::skills::SkillContent] {
        &self.skills
    }

    /// Remove skills by their exact manifest paths.
    pub fn remove_skills_by_paths(&mut self, paths: &[std::path::PathBuf]) -> usize {
        if paths.is_empty() {
            return 0;
        }
        let before = self.skills.len();
        self.skills
            .retain(|skill| !paths.contains(&skill.metadata.path));
        let removed = before - self.skills.len();
        if removed > 0 {
            self.engine_cache.lock().unwrap().take();
            self.context_cache.lock().unwrap().take();
        }
        removed
    }

    /// Register one skill that is already loaded.
    pub fn register_skill_content(&mut self, skill: crate::skills::SkillContent) {
        self.skills.push(skill);
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
    }

    /// Base plus live skills as owned name/instructions pairs.
    pub fn all_skills_content(&self) -> Vec<(String, String)> {
        self.all_skills()
            .into_iter()
            .map(|skill| (skill.metadata.name, skill.instructions))
            .collect()
    }

    /// Register skills from directory.
    pub fn register_skills_from_dir(
        &mut self,
        dir: std::path::PathBuf,
    ) -> Result<(), crate::skills::SkillError> {
        self.register_skills_from_dir_denying(dir, &[])
    }

    /// Register the one skill whose manifest is `manifest`.
    pub fn register_skill_manifest(
        &mut self,
        manifest: std::path::PathBuf,
    ) -> Result<(), crate::skills::SkillError> {
        use crate::skills::SkillLoader;
        let Some(root) = manifest
            .parent()
            .and_then(std::path::Path::parent)
            .map(std::path::Path::to_path_buf)
        else {
            return Ok(());
        };
        let mut loader = SkillLoader::new(root);
        let Ok(metas) = loader.discover() else {
            return Ok(());
        };
        for meta in metas {
            if meta.path != manifest {
                continue;
            }
            let content = loader
                .load(&meta.name)
                .ok_or_else(|| crate::skills::SkillError::NotFound(meta.name.clone()))?;
            self.skills.push(content);
        }
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        Ok(())
    }

    /// Register skills from a directory, skipping every skill whose name appears
    /// in `deny`.
    pub fn register_skills_from_dir_denying(
        &mut self,
        dir: std::path::PathBuf,
        deny: &[String],
    ) -> Result<(), crate::skills::SkillError> {
        use crate::skills::SkillLoader;
        let mut loader = SkillLoader::new(dir.clone());
        loader.discover()?;
        for skill_meta in loader.list() {
            if deny.iter().any(|name| name == &skill_meta.name) {
                continue;
            }
            let content = loader
                .load(&skill_meta.name)
                .ok_or_else(|| crate::skills::SkillError::NotFound(skill_meta.name.clone()))?;
            self.skills.push(content);
        }
        self.skills_dir = Some(dir);
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        Ok(())
    }

    /// Register MCP tools from an MCP client.
    pub async fn register_mcp_tools(
        &mut self,
        client: std::sync::Arc<crate::mcp::McpClient>,
    ) -> Result<(), crate::mcp::McpError> {
        self.register_mcp_tools_with_namespace(client, "mcp").await
    }

    /// Register MCP tools under a namespace (tool names become `{namespace}_{tool}`).
    pub async fn register_mcp_tools_with_namespace(
        &mut self,
        client: std::sync::Arc<crate::mcp::McpClient>,
        namespace: &str,
    ) -> Result<(), crate::mcp::McpError> {
        use crate::mcp::McpToolAdapter;
        let namespace = check_mcp_namespace(namespace)?;

        if client.get_capabilities().await.is_none() {
            client.initialize().await?;
        }

        let tools = client.list_tools().await?;
        let registry = self
            .registry
            .get_or_insert_with(|| Arc::new(ToolRegistry::new()));

        // Preflight first to keep registration atomic.
        let mut seen_names = HashSet::new();
        for tool in &tools {
            if !seen_names.insert(tool.name.clone()) {
                return Err(crate::mcp::McpError::Protocol(format!(
                    "Duplicate MCP tool name in server response: '{}'",
                    tool.name
                )));
            }

            let namespaced_name = format!("{}_{}", namespace, tool.name);
            if registry.get(&namespaced_name).is_some() {
                return Err(crate::mcp::McpError::Protocol(format!(
                    "Failed to register MCP tool '{}': duplicate tool '{}'",
                    tool.name, namespaced_name
                )));
            }
        }

        let reg_mut = Arc::make_mut(registry);
        for tool in tools {
            let schema = tool.input_schema.clone();
            let tool_name = tool.name.clone();
            let namespaced_name = format!("{}_{}", namespace, tool_name);
            reg_mut.mark_mcp_tool(&namespaced_name);
            let mcp_tool: std::sync::Arc<dyn react::tool::registry::AsyncTool> =
                std::sync::Arc::new(McpToolAdapter::new(
                    client.clone(),
                    namespaced_name.clone(),
                    tool_name.clone(),
                    tool.description.clone(),
                    schema,
                ));
            reg_mut.register_async(mcp_tool).map_err(|e| {
                crate::mcp::McpError::Protocol(format!(
                    "Failed to register MCP tool '{}': {}",
                    namespaced_name, e
                ))
            })?;
        }
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        Ok(())
    }

    /// Attach one already-listed MCP tool under `{namespace}_{tool_name}`.
    pub fn add_mcp_tool(
        &mut self,
        namespace: &str,
        tool_name: &str,
        tool: std::sync::Arc<dyn react::tool::registry::AsyncTool>,
    ) -> Result<(), crate::mcp::McpError> {
        let namespace = check_mcp_namespace(namespace)?;
        if tool_name.trim().is_empty() {
            return Err(crate::mcp::McpError::Protocol(
                "MCP tool name must not be empty".to_string(),
            ));
        }
        let namespaced_name = format!("{namespace}_{tool_name}");
        if tool.name() != namespaced_name {
            return Err(crate::mcp::McpError::Protocol(format!(
                "MCP tool name mismatch: expected '{namespaced_name}', got '{}'",
                tool.name()
            )));
        }
        let registry = self
            .registry
            .get_or_insert_with(|| Arc::new(ToolRegistry::new()));
        if registry.get(&namespaced_name).is_some() {
            return Err(crate::mcp::McpError::Protocol(format!(
                "Failed to register MCP tool '{tool_name}': duplicate tool '{namespaced_name}'"
            )));
        }
        Arc::make_mut(registry).mark_mcp_tool(&namespaced_name);
        let registry = self.registry.as_mut().expect("registry just created");
        Arc::make_mut(registry).register_async(tool).map_err(|e| {
            crate::mcp::McpError::Protocol(format!(
                "Failed to register MCP tool '{namespaced_name}': {e}"
            ))
        })?;
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        Ok(())
    }
}

/// Validate an MCP namespace: trimmed, non-empty, `[A-Za-z0-9._-]` only.
fn check_mcp_namespace(namespace: &str) -> Result<&str, crate::mcp::McpError> {
    let namespace = namespace.trim();
    if namespace.is_empty() {
        return Err(crate::mcp::McpError::Protocol(
            "MCP namespace must not be empty".to_string(),
        ));
    }
    if namespace.contains('/') {
        return Err(crate::mcp::McpError::Protocol(format!(
            "Invalid MCP namespace '{namespace}': '/' is not allowed"
        )));
    }
    if !namespace
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(crate::mcp::McpError::Protocol(format!(
            "Invalid MCP namespace '{namespace}': allowed chars are [A-Za-z0-9._-]"
        )));
    }
    Ok(namespace)
}

/// Write `tune` onto a sampling slot and mark the fields it names explicit.
pub(super) fn write_sampling_tune(
    slot: &std::sync::Mutex<crate::agent::tune::ModelTune>,
    policy: &crate::agent::generation::GenerationPipeline,
    tune: &crate::agent::tune::ModelTune,
) {
    if let Ok(mut slot) = slot.lock() {
        slot.overlay(tune);
    }
    let mut facts = policy.facts();
    if tune.temperature.is_some() {
        facts.temperature_source = Some(crate::agent::generation::ParamSource::UserExplicit);
    }
    if tune.reasoning_effort.is_some() {
        facts.reasoning_effort_source = Some(crate::agent::generation::ParamSource::UserExplicit);
    }
    policy.set_facts(facts);
}

/// Record the tunes of the skills one `load_skill` call opened.
pub(super) fn record_loaded_tune(
    slot: &std::sync::Mutex<crate::agent::tune::ModelTune>,
    policy: &crate::agent::generation::GenerationPipeline,
    loaded: &[&crate::skills::SkillContent],
) {
    let mut tune = crate::agent::tune::ModelTune::default();
    for skill in loaded {
        tune.overlay(&skill.metadata.model);
    }
    if tune.is_empty() {
        return;
    }
    log::info!(
        "skill model tune applied for this run: {}",
        loaded
            .iter()
            .map(|skill| skill.metadata.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    write_sampling_tune(slot, policy, &tune);
}

/// Clone implementation for stateless agent.
impl Clone for Agent {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            context_budget: self.context_budget,
            tool_output_caps: self.tool_output_caps.clone(),
            action_intent: std::sync::Mutex::new(self.classified_action_intent()),
            skill_tune: std::sync::Mutex::new(
                self.skill_tune
                    .lock()
                    .map(|tune| tune.clone())
                    .unwrap_or_default(),
            ),
            // A clone starts a run of its own, but it is a copy of this agent's
            // turn: the value the loader wrote travels, the slot does not.
            loaded_skill_tune: Arc::new(std::sync::Mutex::new(
                self.loaded_skill_tune
                    .lock()
                    .map(|tune| tune.clone())
                    .unwrap_or_default(),
            )),
            capability_correlation: Arc::clone(&self.capability_correlation),
            initial_tool_scope: self.initial_tool_scope.clone(),
            provider_request: std::sync::Mutex::new(self.provider_request()),
            auxiliary_usage: std::sync::Mutex::new(react::telemetry::TokenUsage::default()),
            llm: self.llm.clone(),
            registry: self.registry.clone(),
            registry_view: Arc::clone(&self.registry_view),
            skill_runtime: Arc::clone(&self.skill_runtime),
            live_tools: Arc::clone(&self.live_tools),
            live_prompts: Arc::clone(&self.live_prompts),
            conditional_prompts: Arc::clone(&self.conditional_prompts),
            live_skills: Arc::clone(&self.live_skills),
            contribution_projection: self.contribution_projection.clone(),
            skill_catalogue: self.skill_catalogue,
            deferred_tools: self.deferred_tools.clone(),
            deferred_prefixes: self.deferred_prefixes.clone(),
            tool_schema_budget: self.tool_schema_budget,
            required_tools: self.required_tools.clone(),
            schema_withheld: Arc::new(std::sync::RwLock::new(
                self.schema_withheld
                    .read()
                    .map(|set| set.clone())
                    .unwrap_or_default(),
            )),
            aged_tools: Arc::new(std::sync::Mutex::new(
                self.aged_tools.lock().ok().and_then(|memo| memo.clone()),
            )),
            skills_dir: self.skills_dir.clone(),
            skills: self.skills.clone(),
            resilience: self.resilience.clone(),
            session: std::sync::Mutex::new(self.session.lock().unwrap().clone()),
            metrics: self.metrics.clone(),
            hooks: self.hooks.clone(),
            plugins: self.plugins.clone(),
            bus: self.bus.clone(),
            memory: self.memory.clone(),
            memory_recall_limit: self.memory_recall_limit,
            memory_filter: self.memory_filter.clone(),
            memory_token_budget: self.memory_token_budget,
            auto_remember: self.auto_remember,
            plan: self.plan.clone(),
            engine_cache: std::sync::Mutex::new(None),
            context_cache: std::sync::Mutex::new(None),
            system_prompt_cache: std::sync::Mutex::new(None),
            last_stream_tokens: std::sync::Mutex::new(None),
            last_stream_cache_tokens: std::sync::Mutex::new(None),
            last_stream_tool_calls: std::sync::Mutex::new(0),
            last_stream_tool_time: std::sync::Mutex::new(std::time::Duration::ZERO),
            steers: Arc::new(SteerMailbox::new()),
            tool_spill: self.tool_spill.clone(),
            tool_result_sink: self.tool_result_sink.clone(),
            generation_policy: Arc::clone(&self.generation_policy),
            decision_hooks: self.decision_hooks.clone(),
            decision_runtime: self.decision_runtime.clone(),
            last_tools_schema_chars: Arc::clone(&self.last_tools_schema_chars),
        }
    }
}

// Unit Tests

#[cfg(test)]
mod tests;

/// Manual Debug implementation that skips the non-Debug llm field.
impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("config", &self.config)
            .field("skills_dir", &self.skills_dir)
            .field("skills", &self.skills)
            .field("resilience", &self.resilience)
            .finish_non_exhaustive()
    }
}
