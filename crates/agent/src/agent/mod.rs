//! Core agent types: Message, MessageLog, Agent, AgentConfig.

pub mod agentic;
pub mod config;
pub mod context;
/// Immutable host-published contribution snapshots and read-only projections.
pub mod contributions;
pub mod generation;
pub mod hooks;
pub mod plugin;
pub mod prompts;
/// The `model:` tune a workspace file or a skill manifest may declare.
pub mod tune;

pub use self::agentic::{
    Agent, AgentConfig, ConditionalPrompt, DEFAULT_SYSTEM_PROMPT, FallbackProvider,
};
pub use context::{
    AgentReActApp, AgentReactContext, AgentSession, CHECKPOINT_PREAMBLE, COMPACTION_INSTRUCTION,
    CompactionFailure, CompactionOutcome, MAX_STEER_DEPTH, MessageContext, SteerMailbox,
    SteerMessage,
};
pub use contributions::{
    AgentContributionProjection, AgentContributionRevision, AgentContributionSnapshot,
    AgentContributionSnapshotError, AgentContributionSource, AgentRequestLease, AgentRequestView,
    AgentRequestViewError, AgentToolContribution,
};
pub use generation::{
    Decision, GenerationPipeline, Mode, PolicyContext as GenerationPolicyContext,
};
pub use hooks::external::{EventMatcher, ExternalHook, HookDispatcher, HookOutcome};
pub use hooks::{AgentHook, HookContext, HookEvent, HookRegistry};
pub use plugin::{
    AgentPlugin, LlmRequestWrapper, LlmResponseWrapper, PluginRegistry, StreamTokenWrapper,
    ToolCallWrapper, ToolResultWrapper, TurnEndWrapper, TurnStartWrapper,
};
pub use prompts::{
    DEFAULT_PERSONA, HARNESS_IDENTITY, TOOL_GUIDANCE, WORKFLOW_GUIDANCE, compose_system_prompt,
    compose_system_prompt_with, guidance_for_tool,
};
pub use react::llm::{LlmMessage as Message, LlmRequest, LlmResponse, StreamToken};
pub use tune::{
    Frontmatter, ModelTune, Sampling, WORKSPACE_FILE, WORKSPACE_TEMPLATE, ensure_workspace_file,
    split_frontmatter, workspace_tune,
};
