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

// ============================================================================
// Simplified Agent API - Builder Pattern
// ============================================================================

/// Default number of memories a single run recalls when a [`MemoryStore`]
/// is attached with [`Agent::with_memory`].
pub const DEFAULT_MEMORY_RECALL_LIMIT: usize = 5;

/// The typed account of one turn's memory recall (issue #346).
///
/// Diagnostics read THIS, never a rendered prompt: the hits carry provenance
/// and score explanations, the block is the exact text injected, and the skip
/// reason says why nothing was recalled. Trust is a property of the source
/// (retrieved memory is untrusted data) and survives to the assembly snapshot.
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
///
/// `system_prompt` is the stable policy only; retrieved memory is NOT appended
/// to it (issues #439/#440). The memory text rides `memory.block` and is
/// serialized as a framed untrusted context turn in front of the input.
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
///
/// The shell builds an agent per turn, so a per-agent cache would pay a
/// classification completion again on every repeated message. The map is keyed
/// by a hash of (model, message) - no message text is stored - is bounded, and
/// is cleared wholesale when full rather than growing with a conversation.
static INTENT_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<u64, ActionIntent>>,
> = std::sync::OnceLock::new();

fn intent_cache() -> &'static std::sync::Mutex<std::collections::HashMap<u64, ActionIntent>> {
    INTENT_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// One alternate LLM endpoint tried when the primary provider fails.
///
/// A fallback carries its own endpoint, key and model, so one session can
/// span providers (cloud → local, vendor A → vendor B) without touching the
/// primary config. Fallbacks run in the order they were added.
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
    ///
    /// The reference's persona row can carry `complete: true`, which restores
    /// the persona as the sole prompt section after assembly. When this is set,
    /// the host must not append tool guidance or any other section: the prompt
    /// it configured is what the model receives.
    pub persona_complete: bool,
    /// Sampling temperature.
    pub temperature: f32,
    /// Optional completion token cap.
    pub max_tokens: Option<u32>,
    /// Per-request timeout in seconds.
    ///
    /// One number bounds one LLM request at both layers: the engine's own
    /// ceiling around the call, and the idle-socket guard the built-in vendors
    /// put on the wire (see `build_vendor`). A value shorter than a slow
    /// provider's think time reports "Request timed out" for work that was
    /// still running, so a host serving a reasoning model sets this generously;
    /// the reader's Stop is what ends a slow turn. Zero means the shipped
    /// guard, one hour.
    pub timeout_secs: u64,
    /// Retries after the first attempt when a provider failure is transient.
    ///
    /// The engine's own budget, used when the host configures no resilience
    /// layer: 3 means at most four calls for one request. Zero disables
    /// retries, which turns a rate limit into a failed turn.
    pub max_retries: u32,
    /// Maximum ReAct steps before the run is stopped.
    pub max_steps: usize,
    /// Token ceiling for ONE compaction (summarizer) request's input.
    ///
    /// The summarizer receives the oldest and newest slices of the shadowed span
    /// rather than the whole span blindly, so a history larger than the model
    /// window cannot turn into a provider error. The ceiling covers the
    /// system prompt, the instruction and the bounded digest together; the
    /// summary's own output is capped separately. Zero disables the bound and
    /// keeps the legacy whole-span request.
    pub compaction_input_tokens: usize,
    /// The most text one tool result may add to the model context.
    ///
    /// Zero keeps the engine default. A shell with a workspace-level
    /// tool-output setting passes that limit so the session the model reads
    /// obeys the same cap its UI does.
    pub tool_output_cap: usize,
    /// Offer the model a hosted web-search tool.
    ///
    /// A HOSTED tool, not a local one: the provider runs the search and returns
    /// the results in its own stream, so nothing here can execute it. Only the
    /// Responses protocol carries hosted tools, which is why
    /// \`prepare_context\` decides on this flag AND the protocol together - an
    /// OpenAI-compatible chat endpoint would reject the object outright.
    pub web_search: bool,
    /// Run one response's tool calls concurrently instead of one at a time.
    ///
    /// Off by default: a sequential batch keeps the hook and session order a
    /// caller may depend on.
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
///
/// The corpus lives in [`crate::agent::prompts`], where every piece is pinned
/// by a test; this re-export keeps the historical path working.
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
///
/// An installed extension is not a request for its workflow instructions. The
/// host stores contributions here with their provenance and activation terms,
/// and its request assembly injects only the ones the current task, an explicit
/// command or an admitted capability selects. Extension text is always data,
/// never host policy: it cannot grant a capability or weaken a permission.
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

/// Agent is the main abstraction for AI agents with LLM integration,
/// tool registries, and skill management.
#[qserde::Archive]
#[rkyv(crate = qserde::rkyv)]
pub struct Agent {
    config: AgentConfig,
    /// Send-side history ceiling for mid-turn compaction; 0 disables it.
    ///
    /// A runtime policy rather than part of the agent's identity, so it is not
    /// archived: a host sets it from its own context resolution.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    context_budget: usize,
    /// Per-tool overrides of the generic tool-result cap, by tool name.
    ///
    /// A file reader that pages by lines and bytes is bounded already; cutting
    /// its page again with the shell-sized cap would drop the middle of the
    /// page while its continuation pointed past the end, so the model would
    /// silently skip text. The host names the tools whose own bound is the
    /// real one.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    tool_output_caps: std::collections::HashMap<String, usize>,
    /// What the host classified the current turn as asking for.
    ///
    /// Interior mutability because the runner holds the built agent as an
    /// `Arc` and classifies the reader's message at send time, after the
    /// build. The engine reads it through `LlmRequest::intent` and applies the
    /// action contract; `Unknown` leaves the behaviour unchanged.
    ///
    /// None means no turn has been classified yet (a build-time read), so the
    /// initial tool array stays on the broad, safe fallback; Some(Unknown)
    /// means the host classified THIS turn as ordinary conversation.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    action_intent: std::sync::Mutex<Option<ActionIntent>>,
    /// Turn/task/policy correlation the host changes at turn boundaries.
    ///
    /// Capability shims read a snapshot per call, so the tool set built once
    /// for this agent does not freeze the first turn's identity.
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
    ///
    /// The turn's usage report is assembled from provider streams the engine
    /// sees; an auxiliary request made before the stream would otherwise be
    /// billed but missing from the meter. The runner drains this into the
    /// turn's first usage event.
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
    /// Whether skills are advertised as a catalogue rather than searched.
    ///
    /// Off by default: the catalogue is a block in every step's prompt, and
    /// `find_skill` answers the same question on demand.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    skill_catalogue: bool,
    /// Tools kept out of the advertised array by exact name.
    ///
    /// A deferred tool stays registered and callable; the model reaches it
    /// through `find_tool`. The point is prompt bytes: the
    /// advertised array is part of every step's cached prefix.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    deferred_tools: Vec<String>,
    /// Tools kept out of the advertised array by name prefix.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    deferred_prefixes: Vec<String>,
    /// Byte ceiling for the tool definitions one request's initial array
    /// carries. Zero selects the framework default.
    ///
    /// Every initial definition and every `find_tool` reveal spends this ONE
    /// per-turn budget, so a wide registry cannot make each request pay for all
    /// of it. A definition over budget is withheld, not dropped: it stays
    /// registered and callable, and the search that reaches it joins the
    /// request.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    tool_schema_budget: usize,
    /// Names the byte budget must never withhold.
    ///
    /// This is the host's statement that a definition is load-bearing - a tool
    /// the prompt names, a safety tool, the search itself - so it stays in the
    /// array whatever it costs. See [`Agent::require_tool`].
    #[rkyv(with = qserde::rkyv::with::Skip)]
    required_tools: Vec<String>,
    /// Names the byte budget withheld from the current advertisement.
    ///
    /// Written where the array is computed and read by `find_tool`'s
    /// catalogue, so a definition withheld to fit the budget is offered by the
    /// search exactly like one that withheld itself.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    schema_withheld: Arc<std::sync::RwLock<BTreeSet<String>>>,
    /// The ageing decision for the current turn, if one has been taken (issue
    /// #465).
    ///
    /// Memoized rather than recomputed per derivation because the tool array is
    /// the provider's cached prompt prefix: a decision that followed the live
    /// token estimate step by step would flap between two array shapes whenever
    /// a mid-turn fold moved the history back under the ceiling, paying a full
    /// prefix miss each time to save a few kilobytes. One decision per turn
    /// keeps the array - and the cache - stable within the turn; each turn
    /// starts empty, so the next one re-takes it.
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
    system_prompt_cache: std::sync::Mutex<Option<(String, PromptAssembly)>>,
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
    ///
    /// Off by default, and off costs nothing: the pipeline is not entered at
    /// all, so a build that never turns it on behaves exactly as before. In
    /// `Observe` it records the advice it *would* have acted on and leaves the
    /// request untouched.
    #[rkyv(with = qserde::rkyv::with::Skip)]
    generation_policy: Arc<crate::agent::generation::GenerationPipeline>,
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
        }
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
        // Each fallback is built with the same vendor-selection rules as the
        // primary, so `vendor/model` prefixes resolve identically per
        // endpoint. Incomplete entries are skipped rather than registered
        // as unreachable chain links.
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

    /// Classify the current turn for the engine's action contract.
    ///
    /// The host calls this at send time, after the build, so the same agent
    /// can serve an explanation turn and an implementation turn. `Action`
    /// lets the engine spend one directed retry when a reply answers with
    /// prose and no tool ran; `Explanation` and `Unknown` apply no policy.
    /// The classification is never serialized to the provider.
    pub fn set_action_intent(&self, intent: ActionIntent) {
        if let Ok(mut slot) = self.action_intent.lock() {
            *slot = Some(intent);
        }
    }

    /// The shared turn/task/policy state capability shims read per call.
    ///
    /// The host holds the same handle when it builds shims, so changing the
    /// turn here reaches tools that were composed for an earlier turn.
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

    /// Restrict the initial tool array to a host-declared core scope for work
    /// turns (issue #435).
    ///
    /// A conversation then advertises only the discovery surface, and a work
    /// turn advertises the core definitions; every other registered tool stays
    /// callable through find_tool. Call this once, when the tool set is built.
    /// An agent that never sets a scope keeps the historical broad array.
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
    ///
    /// A host turns it on with [`Self::set_generation_policy_mode`] and reads
    /// the result from [`Self::generation_policy_decision`]. The pipeline is
    /// shared by clones of the agent, so a diagnostic reads the same record the
    /// turn wrote.
    pub fn generation_policy(&self) -> &Arc<crate::agent::generation::GenerationPipeline> {
        &self.generation_policy
    }

    /// Enable or disable generation-policy decisions for subsequent requests.
    ///
    /// `Off` is the default and costs nothing at all; `Observe` runs the
    /// pipeline and records what it would have changed without modifying any
    /// request. No mode that edits a request ships in this phase.
    pub fn set_generation_policy_mode(&self, mode: crate::agent::generation::Mode) {
        self.generation_policy.set_mode(mode);
    }

    /// Set the mode by configuration name (`"off"` or `"observe"`).
    ///
    /// Returns false and changes nothing for any other name, so a typo in a
    /// setting cannot silently enable a policy.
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
    ///
    /// One snapshot feeds diagnostics and every request's `provider_request`
    /// field, so the recorded request cannot drift from the assembly report.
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
        // Every model call has a typed snapshot, even when the host did not
        // pre-populate identities: adapters never need to fall back to reading
        // the session (issue #427).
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
        request.temperature = Some(self.config.temperature);
        request.max_tokens = self.config.max_tokens;
        request.reasoning_effort = self
            .config
            .reasoning_effort
            .as_deref()
            .map(react::llm::ReasoningEffort::from_name);
        request.api_mode = react::llm::ApiMode::from_name(&self.config.api_mode);
        Some(request)
    }

    /// Ask the configured model to classify one reader message.
    ///
    /// The host's lexical classifier runs first; this is the fallback that
    /// gives an UNKNOWN turn a semantic second opinion. Errors, a timeout and a
    /// reply that names none of the labels return None, so the caller keeps the
    /// lexical answer instead of losing the turn. The request is bounded to
    /// two thousand characters and eight output tokens - the classifier is a
    /// label, not a turn - and the answer is cached by message so a repeated
    /// message pays one completion, not one per turn.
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
        // One retry for a transient provider failure, so a brief outage does
        // not immediately drop the semantic opinion; a persistent failure
        // keeps the lexical answer instead of failing the turn.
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
    ///
    /// The runner adds it to the turn's usage report, so a classification
    /// completion is billed and metered like the rest of the turn.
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
    ///
    /// Zero disables it. The host passes the same resolved window it prices a
    /// turn against; the engine keeps a fixed reserve for the persona and tool
    /// schemas.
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
    ///
    /// For a tool that already bounds its own payload by lines and bytes (the
    /// paged file readers), the generic cap would cut that page a second time
    /// and the page's continuation would skip the cut text. A host names such
    /// tools here so their own window is the whole bound.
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
    ///
    /// A child build copies the parent's map, so a paged reader keeps its own
    /// bound one level down instead of falling back to the shell-sized cap.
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
    ///
    /// Zero selects [`react::engine::DEFAULT_SCHEMA_BUDGET`], which is the same
    /// limit discovery already spends. The initial array and every later
    /// `find_tool` reveal are priced against that one number, so a wide
    /// registry - MCP servers, extension packages, a preset with every bundle
    /// on - cannot make each step re-send every definition.
    ///
    /// A definition over the budget is withheld, never dropped: it stays
    /// registered and callable, and the search that reaches it is admitted in
    /// its place.
    #[must_use]
    pub fn with_tool_schema_budget(mut self, bytes: usize) -> Self {
        self.tool_schema_budget = bytes;
        // The engine registers the search from the same decision, so both
        // caches derive from the new bound; a stale engine would advertise an
        // array the request can no longer reach through `find_tool`.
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
    ///
    /// The host names the definitions the standing prompt refers to and the
    /// ones a turn cannot safely lose. A required definition is admitted even
    /// when it overdraws the ceiling; the overdraft is reported by
    /// [`Agent::tool_admission`], not paid for by dropping it.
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
    ///
    /// Matching items are appended to the system prompt before the model
    /// is called; see [`Agent::recalled_context`].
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
    ///
    /// Build one with [`MetadataFilter::new`] to scope memory to a user,
    /// project, or source; pass `None` to clear the restriction.
    pub fn set_memory_filter(&mut self, filter: Option<MetadataFilter>) {
        self.memory_filter = filter;
    }

    /// Bound one recall by estimated tokens (issue #345), in addition to the
    /// item limit. `None` removes the budget.
    pub fn set_memory_token_budget(&mut self, budget: Option<usize>) {
        self.memory_token_budget = budget;
    }

    /// Enable or disable automatic remembering of completed exchanges.
    ///
    /// When on, every run that finishes through [`Agent::react`] or
    /// [`Agent::stream`] stores one `User: … / Assistant: …` note in the
    /// attached memory (a no-op when none is attached), so later runs recall
    /// it through the system prompt. Off by default.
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
    ///
    /// Hand a clone to [`crate::tools::PlanTool::new`] when registering the
    /// `update_plan` tool, and read results back with [`Agent::plan_items`].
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
    ///
    /// The engine appends it to the session as a user turn at the top of the
    /// next step - before that step derives its request - so a message pushed
    /// while a request is in flight is carried by the FOLLOWING request, never
    /// by the one already streaming. The session records it at the point it is
    /// taken, which is what makes the transcript show where the reader
    /// interjected.
    ///
    /// Returns false when the mailbox already holds
    /// [`MAX_STEER_DEPTH`](crate::agent::context::MAX_STEER_DEPTH)
    /// messages; nothing is queued in that case. The host decides whether a
    /// turn is running before calling this: the mailbox exists for the agent's
    /// lifetime, but a turn that never reaches another step cannot take from it
    /// (use [`Agent::take_undelivered_steers`] then).
    pub fn steer(&self, content: impl Into<Content>, ticket: u64) -> bool {
        self.steers.push(SteerMessage {
            content: content.into(),
            ticket,
        })
    }

    /// The mailbox this agent's running turn drains.
    ///
    /// A host shares it with its own state so a control can steer the turn it
    /// belongs to without holding the agent.
    #[must_use]
    pub fn steers(&self) -> &Arc<SteerMailbox> {
        &self.steers
    }

    /// Take back every message no step ever took, oldest first.
    ///
    /// A turn that ends before reaching another step leaves its mailbox
    /// unread; the host restores those messages rather than losing them.
    pub fn take_undelivered_steers(&self) -> Vec<u64> {
        self.steers.withdraw()
    }

    /// Install the callback told each ticket as the running turn takes it.
    ///
    /// The callback runs on the turn's own task, outside the mailbox lock; a
    /// host that needs to record the message at the point it was taken hooks
    /// here. Installing a second sink replaces the first.
    pub fn on_steered<F>(&self, sink: F)
    where
        F: Fn(u64) + Send + Sync + 'static,
    {
        self.steers.set_sink(Some(Arc::new(sink)));
    }

    /// Store one completed exchange when auto-remember is on.
    ///
    /// Blank prompts or replies are skipped and the reply is truncated to
    /// keep a single note from dominating the store. Failures stay silent:
    /// a run must succeed even when its memory cannot be written.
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
    ///
    /// Returns `None` when no memory is attached.
    pub async fn remember(&self, content: impl Into<String>) -> Option<MemoryItem> {
        self.remember_with(content, None).await
    }

    /// Store `content` with `metadata` in the attached memory.
    ///
    /// Legacy best-effort surface: a commit failure is logged and `None` is
    /// returned. Use [`Agent::try_remember`] for the typed commit guarantee
    /// (issue #342).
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
    ///
    /// Returns `Ok(None)` when no memory is attached; `Err` when the store
    /// refused or failed the commit. The caller can distinguish persisted from
    /// rejected from failed without reading logs.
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
    ///
    /// Returns `None` when no memory is attached, the query is blank, the
    /// recall limit is zero, or nothing matches. The returned text is
    /// deterministic for a given store order so prompt assembly is stable.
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
    ///
    /// This is the seam the prompt assembly uses: hybrid multilingual ranking,
    /// scope/metadata filtering before ranking, per-hit provenance and score
    /// explanations, and an observable skip reason. The rendered block keeps
    /// the legacy "Relevant memory:" format byte-for-byte.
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
    ///
    /// The shell uses this to add capability guidance (for example, when the
    /// subagent tool is installed) without rebuilding the agent or dropping the
    /// persona and skill instructions already in the prompt.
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
    ///
    /// The default is `find_skill`: no catalogue block in the prompt, and the
    /// model asks for the skill a request needs. Turning this on restores the
    /// ranked catalogue and stops advertising `find_skill`; the two are
    /// alternatives, not layers, because an agent that carries both pays for
    /// the catalogue and the search.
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
    ///
    /// The tool stays registered and callable. What changes is that its schema
    /// is no longer sent on every step: `find_tool` is
    /// advertised instead, and the model reaches it on demand. Use this for the
    /// long tail, not for a tool the prompt itself names.
    #[must_use]
    pub fn defer_tool(mut self, name: impl Into<String>) -> Self {
        self.deferred_tools.push(name.into());
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        self
    }

    /// Keep every tool whose name starts with `prefix` out of the array.
    ///
    /// Prefixes fit MCP namespaces, which register as `{namespace}_{tool}`.
    #[must_use]
    pub fn defer_tool_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.deferred_prefixes.push(prefix.into());
        self.engine_cache.lock().unwrap().take();
        self.context_cache.lock().unwrap().take();
        self
    }

    /// Whether this name is withheld from the advertised array by name or
    /// prefix.
    ///
    /// An MCP tool is withheld by default; see [`Agent::defer_tool`] for the
    /// rest.
    pub fn is_deferred_tool(&self, name: &str) -> bool {
        self.deferred_tools.iter().any(|exact| exact == name)
            || self
                .deferred_prefixes
                .iter()
                .any(|prefix| name.starts_with(prefix.as_str()))
    }

    /// Whether the POLICY withholds any registered tool: a tool that marks
    /// itself deferred, an MCP tool, or a name this agent was told to defer.
    ///
    /// This is the part of what the request omits that does not depend on the
    /// byte budget; [`Agent::has_deferred_tools`] adds the budget's own answer.
    fn has_policy_withheld_tools(&self) -> bool {
        // A host that deferred a name before the tool existed still gets the
        // way back to it: the policy is what it asked for, not what happened to
        // be registered at the instant the engine was built.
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
    ///
    /// Read from the registries rather than from a stored list, so a package's
    /// late tool is classified by the same rule as a built-in. A host that
    /// deferred a name before the tool existed contributes no name here: there
    /// is nothing to filter yet, and the engine still registers the search.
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
    ///
    /// False means `find_tool` has nothing to find, so it is not advertised
    /// either: two tools that can only answer "none" are prompt bytes for no
    /// capability.
    pub fn has_deferred_tools(&self) -> bool {
        // A host-declared scope can withhold tools on any future turn, so the
        // search must be registered even when THIS turn needs none: the engine
        // outlives a single turn (issue #435).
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

    /// The definitions this turn could carry before the byte budget.
    ///
    /// Policy-withheld names (deferred, MCP, host-deferred) are removed first.
    /// The remaining set is then scoped by the classified intent (issue #435):
    /// a work turn keeps the host's core; a conversation keeps only
    /// provider-owned definitions, and every local execution tool becomes
    /// discoverable. An UNCLASSIFIED agent keeps the broad array, which is the
    /// safe fallback for a host that has not classified the turn.
    ///
    /// A definition the conversation has stopped using leaves here too, when the
    /// request is over its send-side ceiling (see `Agent::aged_tool_names`). It
    /// is reported with [`react::tool::admission::WithheldReason::Aged`], so
    /// `find_tool` still lists it and the model still has a way back to it.
    fn scope_candidates(
        &self,
    ) -> (
        Vec<react::llm::LlmTool>,
        Vec<react::tool::admission::WithheldTool>,
    ) {
        let withheld = self.policy_withheld_names();
        let aged = self.aged_tool_names();
        let mut aged_withheld: Vec<react::tool::admission::WithheldTool> = Vec::new();
        let tools: Vec<react::llm::LlmTool> = self
            .all_tools()
            .into_iter()
            .filter(|tool| {
                if withheld.contains(&tool.name) {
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
            .collect();
        let (tools, mut scoped_withheld) = match (
            self.classified_action_intent(),
            self.initial_tool_scope.as_ref(),
        ) {
            (Some(intent), Some(scope)) => {
                react::tool::admission::split_for_intent(intent, tools, scope)
            }
            _ => (tools, Vec::new()),
        };
        scoped_withheld.append(&mut aged_withheld);
        scoped_withheld.sort_by(|left, right| left.name.cmp(&right.name));
        (tools, scoped_withheld)
    }

    /// Names whose definitions left the request because the conversation
    /// stopped using them (issue #465).
    ///
    /// The motivating cost is a long conversation's tool array: a request that
    /// is already over its send-side ceiling still pays every definition on
    /// every step, including the ones the model has not touched for many turns.
    /// A definition that was called once and then idle for
    /// [`AGED_TOOL_IDLE_TURNS`] user turns is withheld from the array and stays
    /// one `find_tool` call away, which is the trade the intent scope and the
    /// byte budget already make.
    ///
    /// Three rules keep it safe:
    ///
    /// - **Discovered only.** Ageing is about what the conversation ASKED for:
    ///   the eligible set is read from the `find_tool` results in the history
    ///   (`react::tool::admission::discovered_tool_names`). A core tool the host
    ///   advertises from the start is never withheld, however long it goes
    ///   unused - that would be a change to what the agent offers, not
    ///   housekeeping of what it accumulated.
    /// - **Pressure only.** Nothing is aged while the request fits: the array a
    ///   healthy conversation carries is the array it always carried.
    /// - **Called at least once.** A tool the conversation never used is one it
    ///   may use next; only a tool that left the working set after being in it
    ///   is stale. A discovery handed over and never called has its own clock
    ///   (the engine's `AGED_DISCOVERY_IDLE`).
    /// - **Required tools stay.** A name the host promised is never aged out.
    ///
    /// The history is read with `try_lock`: a caller that already holds the
    /// session (a host rendering its own transcript) gets the unaged array
    /// rather than a deadlock, and the next turn, whose lock is free, ages it.
    ///
    /// The decision is taken ONCE per user turn and then reused (see
    /// `Agent::aged_tools`). A conversation's history moves every step, and the
    /// mid-turn fold moves it back under the ceiling, so a decision that
    /// followed it step by step would restore and re-withhold the same
    /// definitions several times inside one turn - each time invalidating the
    /// provider's cached prefix, which costs more than the definitions save. The
    /// array a turn starts with is the array it keeps; a definition that comes
    /// back mid-turn does so through `find_tool`'s reveal, which is per step by
    /// design.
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
    ///
    /// Two passes in the one case that needs them: when the budget withholds a
    /// definition and neither policy nor intent scoped anything, the search
    /// joins the array and is priced WITH the definitions it makes reachable.
    /// The second pass can withhold one more definition behind the search's own
    /// bytes, which is the same trade the first pass made.
    ///
    /// Definitions withheld by intent are appended to the same admission
    /// report, so one decision still names every definition the request omits
    /// and find_tool can reach it.
    fn admit_model_tools(&self) -> react::tool::admission::Admission {
        let (mut candidates, mut intent_withheld) = self.scope_candidates();
        let search = self.has_policy_withheld_tools() || !intent_withheld.is_empty();
        let mut policy = self.admission_policy(search);
        if search {
            candidates.push(discovery::find_tool_definition());
        }
        let mut admission = react::tool::admission::admit(candidates, &policy);
        if !search && admission.has_withheld() {
            policy.required.insert(discovery::FIND_TOOL.to_string());
            let (mut candidates, _) = self.scope_candidates();
            candidates.push(discovery::find_tool_definition());
            admission = react::tool::admission::admit(candidates, &policy);
        }
        admission.withheld.append(&mut intent_withheld);
        admission
            .withheld
            .sort_by(|left, right| left.name.cmp(&right.name));
        admission
    }

    /// The current admission decision for the initial tool array.
    ///
    /// A host prices and logs the array from this one decision, so a definition
    /// it reports as withheld is exactly one `find_tool` can offer. The
    /// decision is also published where the search's catalogue reads it. The
    /// result depends on the current intent and scope: the three withhold paths
    /// (policy, intent, byte budget) are one report, one catalogue.
    pub fn tool_admission(&self) -> react::tool::admission::Admission {
        let admission = self.admit_model_tools();
        if let Ok(mut set) = self.schema_withheld.write() {
            *set = admission.withheld_set();
        }
        admission
    }

    /// Every registered tool, whether or not the request advertises it.
    ///
    /// The build registry and the live overlay are one list here because they
    /// are one list to the model: an extension package applies after the build,
    /// so its tools never pass through the registry, and a surface that read
    /// only the registry hid every one of them.
    ///
    /// The overlay has its own namespace, so the same name can exist on both
    /// sides; the registry is pushed first and the sort is stable, so the
    /// built-in definition wins the de-duplication. Names are sorted because
    /// the array is part of the provider's cached prompt prefix and must be a
    /// function of the set, not of registration order. The hosted tools the
    /// provider runs itself are not included: nothing here executes them.
    ///
    /// A deferred tool IS in this list: it exists and it can be called, it is
    /// simply not sent. [`Agent::model_tools`] is the projection a request
    /// carries; this one is what a capability pane lists.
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
    ///
    /// This is [`Agent::all_tools`] minus everything withheld: a tool marked
    /// [`react::tool::Tool::deferred`], an MCP tool (withheld by default), any
    /// name this agent was told to defer, a definition the turn's intent scope
    /// leaves out (issue #435), and every definition the byte budget could not
    /// admit. The model reaches a withheld tool through `find_tool`; the tools
    /// that search reports join the next request, so the provider sees only the
    /// definitions the model asked for.
    ///
    /// The array is the ONE derivation a request, a capability pane and the
    /// host's own metering read ([`Agent::tool_admission`] carries the
    /// decision, sizes included). It is name-sorted because it is part of the
    /// provider's cached prompt prefix.
    pub fn model_tools(&self) -> Vec<react::llm::LlmTool> {
        self.tool_admission().tools
    }

    /// Every tool the current Runtime/Workspace Capability View admits,
    /// including definitions the initial array withholds.
    ///
    /// Extension prompt activation reads THIS, never the model-visible array:
    /// an admitted deferred capability is absent from the request by design, and
    /// its absence must not make its extension invisible to activation (issue
    /// #436). Invocation authorization is still a separate decision.
    ///
    /// The names are collected from the registrations, not projected from
    /// [`Agent::all_tools`]: activation compares a set of names, so materializing
    /// every definition (and pricing its schema) to answer with the name it
    /// already holds was work no caller can observe. The set is
    /// [`Agent::all_tools`]' own - registry first, live overlay second, sorted,
    /// de-duplicated - so the two accessors cannot list different tools.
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
    ///
    /// A repeated owner+id+kind replaces the earlier record, so an upgraded
    /// package cannot leave a stale instruction body behind (issue #436).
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
    ///
    /// The workspace's skill switches are keyed by name. The settings scan
    /// already honors them for the skills it finds, but a package's skills are
    /// registered after that scan - the extension platform through the live
    /// overlay, the legacy shim through the build's own list - so the switch has
    /// to be applied to the finished set or the menu and the model would
    /// disagree about which skills are on.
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
    ///
    /// A host that suspends and resumes a package owns its contributions: the
    /// content it installed is what it must be able to put back, and re-reading
    /// the package directory would race a package that was uninstalled in
    /// between. The returned values are owned because the overlay lives behind a
    /// lock.
    pub fn live_skills(&self) -> Vec<crate::skills::SkillContent> {
        self.live_skills
            .read()
            .map(|skills| skills.clone())
            .unwrap_or_default()
    }

    /// Base skills plus the live extension overlay.
    ///
    /// The overlay is where a package's `SKILL.md` files land: the extension
    /// platform loads them after the build, so `skills` alone is the
    /// pre-extension set. Anything that answers "which skills does this agent
    /// have" - the model catalogue, the `load_skill` tool, the reader's own
    /// `/name` gesture, subagent inheritance - reads this method, so a skill
    /// cannot be loadable and unlisted at the same time.
    pub fn all_skills(&self) -> Vec<crate::skills::SkillContent> {
        let mut skills = self.skills.clone();
        if let Ok(live) = self.live_skills.read() {
            skills.extend(live.iter().cloned());
        }
        skills
    }

    /// The skill catalogue this agent offers the model.
    ///
    /// A projection of [`Agent::all_skills`] with the model-invocable half
    /// only: a skill whose manifest reserves it for the reader stays out, and
    /// the overlay's own entries are included because a package's skills are
    /// exactly as model-visible as a built-in one.
    ///
    /// Sorted by name because the catalogue is rendered into the system prompt
    /// and is therefore part of the provider's cached prefix; de-duplicated
    /// because the overlay and the base set have separate namespaces, with the
    /// base entry winning a collision.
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
    ///
    /// A host that rebuilds the model session from its own transcript (BSH)
    /// uses this to decide whether to seed the chain of thought it stored for
    /// display. DeepSeek answers `true` once tools are offered.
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
    ///
    /// Tools go to the agent's own tool registry, hooks to the existing
    /// [`AgentPlugin`] registry, and skills through the agent's `SKILL.md`
    /// reader. This is the seam a host uses so an extension's tools and hooks
    /// are actually in the next turn rather than only in a side table.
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
    ///
    /// A run in progress holds the engine out of the cache, so this does not
    /// interrupt one: it drops the idle engine, and the next run rebuilds it.
    /// Drop the stream returned by [`Agent::stream`] to cancel a streaming
    /// run; [`Agent::react`] has no cancellation handle.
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
    ///
    /// A host that composes its tools through the capability model builds the
    /// registry itself; this swaps it in and drops the cached engine and
    /// context snapshots, so the next turn sees exactly the composed set.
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
    ///
    /// This is the revocation seam used by extension Fiber cleanup. It also
    /// invalidates the cached engine/context so subsequent turns cannot retain
    /// the old tool snapshot.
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
    ///
    /// Read from [`Agent::all_skills`]: a package's skills are exactly as
    /// model-visible as a built-in one, and a schema list that skipped the live
    /// overlay would describe a catalogue the request does not carry.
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
    ///
    /// Events carry names, counts and outcomes only; instruction bodies and
    /// prompts never enter them. A host that evaluates Skill effectiveness
    /// drains these after a turn.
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
    ///
    /// The agent has already parsed every manifest it registered, so a host
    /// that must answer a skill the READER invoked by name - the slash-name
    /// gesture a palette inserts - can read the instructions and their skill
    /// directory from here instead of re-reading the file on the request
    /// path. A skill switched off in the host's settings was never registered,
    /// so it is absent here too, which is what keeps this eager path and the
    /// load_skill tool answering from one set.
    ///
    /// The set includes the live overlay, so a package's skill answers the
    /// `/name` gesture exactly as the catalogue and the loader do. The result
    /// is owned because the overlay lives behind a lock, and the content is a
    /// parse the caller is about to render anyway.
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
    ///
    /// This is the pre-extension set: a package's `SKILL.md` files are loaded
    /// into the live overlay after the build and are not here. A host that
    /// mirrors, inherits or displays the agent's skills wants
    /// [`Agent::all_skills`] instead; this accessor stays for callers that
    /// really mean "what the directory scan produced".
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
    ///
    /// This is the inheritance path: a child agent receives its parent's
    /// parsed skills rather than a directory to re-scan, so registering N
    /// skills costs N pushes and no file I/O. The policy travels with the
    /// content: a user-only skill stays user-only for the child.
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
    ///
    /// This is the seam a caller uses when it has ALREADY decided which skills
    /// belong in the agent: a settings pane that discovered and deduplicated
    /// them across several roots knows more than a walk of one directory does,
    /// so it hands over each survivor rather than re-deriving the set here. The
    /// manifest is the skill's own `<skill-dir>/SKILL.md`; the parsing is the
    /// same reader every other registration path uses, so the frontmatter format
    /// stays defined in exactly one place.
    ///
    /// A manifest that has vanished since the scan is a no-op, not an error: the
    /// caller's list was authoritative at the moment it was taken, and a skill
    /// deleted in between should thin the set rather than fail the turn.
    pub fn register_skill_manifest(
        &mut self,
        manifest: std::path::PathBuf,
    ) -> Result<(), crate::skills::SkillError> {
        use crate::skills::SkillLoader;
        // The loader discovers skills as CHILD directories of the root it is
        // given, so the root is the skill directory's PARENT - the source
        // directory itself - and the manifest is re-checked under that name.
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
    ///
    /// The caller passes what it does **not** want rather than a list of what it
    /// does, so a skill added to the directory later is picked up without anyone
    /// having to opt in — the same reading of "who owns this choice" that MCP
    /// servers invert, because those are configured by hand one at a time.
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
    ///
    /// [`Agent::register_mcp_tools_with_namespace`] performs the handshake and
    /// tool listing itself, which needs the network while the agent is mutably
    /// borrowed. Callers that must list tools outside that borrow (the GUI
    /// holds its agent behind a `std::sync::Mutex`) can `initialize`/`list_tools`
    /// first and then attach each tool with this synchronous method.
    ///
    /// `tool` is usually an [`crate::mcp::McpToolAdapter`], optionally wrapped
    /// by the caller (for example in an approval gate that delegates `name()`).
    /// Its [`react::tool::registry::AsyncTool::name`] must return exactly
    /// `{namespace}_{tool_name}`; the name is what the registry keys on and
    /// what gets marked as MCP-originated.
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
///
/// Returns the trimmed namespace on success. Shared by the one-shot
/// registration path and [`Agent::add_mcp_tool`] so both reject the same
/// shapes.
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

/// Clone implementation for stateless agent.
impl Clone for Agent {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            context_budget: self.context_budget,
            tool_output_caps: self.tool_output_caps.clone(),
            action_intent: std::sync::Mutex::new(self.classified_action_intent()),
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
            skill_catalogue: self.skill_catalogue,
            deferred_tools: self.deferred_tools.clone(),
            deferred_prefixes: self.deferred_prefixes.clone(),
            tool_schema_budget: self.tool_schema_budget,
            required_tools: self.required_tools.clone(),
            // A clone gets its own record: the array it advertises is its own
            // decision, and a shared set would let one agent's budget withhold
            // a definition for the other. The ageing memo travels with the
            // session copy the clone took, so it starts at the same turn index.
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
            // A clone is a separate stateless agent, so it gets its own
            // mailbox: sharing one would let a clone take (or withdraw) the
            // other's mid-turn messages.
            steers: Arc::new(SteerMailbox::new()),
            tool_spill: self.tool_spill.clone(),
            tool_result_sink: self.tool_result_sink.clone(),
            // Shared, like the policy snapshot itself: a clone of the agent
            // observes the same mode and appends to the same record, so a
            // diagnostic cannot read a different pipeline than the turn ran.
            generation_policy: Arc::clone(&self.generation_policy),
        }
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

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
