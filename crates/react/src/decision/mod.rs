//! Decision Intelligence runtime: explicit finite-candidate decisions with a
//! versioned contract registry, provider-neutral domain, calibration-aware
//! evaluator, redacted journal, offline evaluation and opt-in engine hooks.
//!
//! The runtime is an optional, explicitly enabled dependency: with no
//! `[decision]` section or `enabled = false`, callers keep their original LLM
//! path and no provider is constructed or called.

pub mod adapters;
pub mod benchmark;
pub mod calibration;
pub mod config;
pub mod context;
pub mod contract;
pub mod evaluator;
pub mod integration;
pub mod journal;
pub mod orchestrator;
pub mod provider;
pub mod types;

pub use adapters::http_json::{
    HttpJsonAdapter, HttpJsonProviderAdapter, JsonHttpTransport, MockJsonHttpTransport,
    ReqwestJsonTransport,
};
pub use adapters::jev::{HttpJevTransport, JevTransport, MockJevTransport};
pub use adapters::jev::{JevAdapter, JevProviderAdapter};
pub use adapters::systemone::{SystemOneAdapter, SystemOneOptions, SystemOneProviderAdapter};
pub use calibration::{
    CalibrationMetrics, CalibrationProfile, CalibrationSample, CalibrationTable, ReliabilityBin,
    ThresholdFit, ThresholdFitConstraints, ThresholdProfile, ThresholdTable,
};
pub use config::{
    DecisionConfig, DecisionConfigError, DecisionProviderAdapter, DecisionProviderRegistry,
    DeterministicProviderAdapter, MockProviderAdapter, ProviderConfig,
};
pub use context::{DecisionContext, DecisionContextBuilder, TrustLabel};
pub use contract::{
    AbstentionPolicy, ContractPolicy, ContractStatus, DecisionContract, DecisionContractRegistry,
    ErrorCost, RubricItem, ScoreSemantics,
};
pub use evaluator::{
    AdoptionMode, DecisionEvaluator, EvaluationResult, FallbackState, disposition_for,
};
pub use integration::{
    ActionSafetyInput, ActionSafetyOutcome, CombinedAcceptance, DecisionHooks, DecisionIntegration,
    DelegationTarget, DeterministicAcceptance, LoopGuardOutcome, ModelCandidate,
    ModelHardRequirements, ModelRoutingInput, ModelRoutingOutcome, ToolCandidate, ToolRankingInput,
    ToolRankingOutcome, filter_delegation_targets, filter_model_candidates, resolve_loop_guard,
};
pub use journal::{
    DecisionEvent, DecisionEventSink, DecisionJournal, JournalAccess, JournalConfig, JournalQuery,
    LogEventSink, MemoryEventSink,
};
pub use orchestrator::{
    DecisionEngine, DecisionRun, DecisionRuntime, DecisionRuntimeState, builtin_contract_registry,
    builtin_contracts, contract_ref, system_clock_ms,
};
pub use provider::{
    CancelToken, DecisionProvider, DecisionProviderRouter, DeterministicProvider, MockBehavior,
    MockProvider, ProviderCapabilities, ProviderError, ProviderHealth, ProviderRouterConfig,
    ProviderSnapshot, RoutedResult,
};
pub use types::{
    BinaryOutput, CURRENT_PROTOCOL_VERSION, CalibrationStatus, CandidateScore, ChoiceOutput,
    ContractRef, Correlation, DataClassification, DecisionBudget, DecisionCandidate, DecisionError,
    DecisionEvaluation, DecisionId, DecisionOutcome, DecisionRecord, DecisionRequest,
    DecisionRequestId, DecisionRisk, DecisionType, FallbackAction, PolicyDisposition,
    ProbabilityEntry, ProviderOutput, ProviderResult, ProviderUsage, ReasonCode, Recommendation,
    ScoreOutput,
};
