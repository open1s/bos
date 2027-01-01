//! Engine hook integration, shadow-mode parity, fallback isolation, final
//! scenarios and benchmark comparisons for Decision Intelligence.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::json;

use react::decision::benchmark::{
    BenchmarkCase, BenchmarkCaseResult, BenchmarkStrategy, DecisionOnlyStrategy,
    GroundTruthAcceptance, HybridStrategy, Label, LlmBaseline, LlmOnlyStrategy, TaskAcceptance,
    compare_noninferiority, dump_cases_jsonl, load_cases_jsonl, run_benchmark,
};
use react::decision::calibration::{CalibrationProfile, ThresholdProfile};
use react::decision::config::{DecisionConfig, ProviderConfig};
use react::decision::evaluator::{AdoptionMode, DecisionEvaluator};
use react::decision::integration::{
    DecisionHooks, DecisionIntegration, DelegationTarget, DeterministicAcceptance, ModelCandidate,
    ModelHardRequirements, ModelRoutingInput, ModelRoutingOutcome, ToolRankingInput,
    ToolRankingOutcome, filter_delegation_targets, filter_model_candidates, resolve_loop_guard,
};
use react::decision::journal::{DecisionJournal, JournalAccess, JournalConfig, JournalQuery};
use react::decision::orchestrator::{
    DecisionEngine, DecisionRuntime, DecisionRuntimeState, builtin_contract_registry, contract_ref,
};
use react::decision::provider::{
    DecisionProvider, DecisionProviderRouter, DeterministicProvider, MockBehavior, MockProvider,
    ProviderRouterConfig,
};
use react::decision::types::{
    BinaryOutput, CandidateScore, ChoiceOutput, Correlation, DecisionCandidate, DecisionId,
    DecisionOutcome, DecisionRisk, FallbackAction, PolicyDisposition, ProviderResult,
    ProviderUsage, Recommendation,
};
use react::engine::{ReActEngineBuilder, ReactError};
use react::llm::types::{Content, LlmTool};
use react::llm::{
    LlmClient, LlmContext, LlmError, LlmRequest, LlmResponseResult, LlmSession, StreamToken,
    TokenStream,
};
use react::runtime::ReActApp;
use react::tool::registry::{FnTool, ToolVariant};

#[derive(Default)]
struct TestApp;

impl ReActApp for TestApp {
    type Session = LlmSession;
    type Context = LlmContext;
}

struct CapturingLlm {
    requests: Arc<Mutex<Vec<LlmRequest>>>,
    calls: Arc<AtomicUsize>,
    fail: Option<String>,
    tool_call_first: bool,
}

impl CapturingLlm {
    fn new() -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(AtomicUsize::new(0)),
            fail: None,
            tool_call_first: false,
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            fail: Some(message.to_string()),
            ..Self::new()
        }
    }
}

#[async_trait]
impl LlmClient<LlmSession, LlmContext> for CapturingLlm {
    async fn complete(
        &self,
        _persona: Option<String>,
        request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> LlmResponseResult {
        self.requests.lock().expect("requests lock").push(request);
        if let Some(message) = &self.fail {
            return Err(LlmError::Other(message.clone()));
        }
        Err(LlmError::Other(
            "non-streaming path unused in this test".into(),
        ))
    }

    async fn stream_complete(
        &self,
        _persona: Option<String>,
        request: LlmRequest,
        _session: &mut LlmSession,
        _context: &mut LlmContext,
    ) -> Result<TokenStream, LlmError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.requests.lock().expect("requests lock").push(request);
        if let Some(message) = &self.fail {
            return Err(LlmError::Other(message.clone()));
        }
        let tokens = if self.tool_call_first && call == 1 {
            vec![
                Ok(StreamToken::ToolCall {
                    name: "read_file".into(),
                    args: json!({}),
                    id: Some("call-1".into()),
                }),
                Ok(StreamToken::Done),
            ]
        } else {
            vec![Ok(StreamToken::Text("ok".into())), Ok(StreamToken::Done)]
        };
        Ok(Box::pin(futures::stream::iter(tokens)))
    }

    fn supports_tools(&self) -> bool {
        true
    }

    fn provider_name(&self) -> &'static str {
        "capturing"
    }
}

fn tool(name: &str, description: &str) -> LlmTool {
    LlmTool::function(name, description, json!({ "type": "object" }))
}

fn test_context() -> LlmContext {
    LlmContext {
        tools: vec![
            tool("read_file", "read one file"),
            tool("bash", "run one shell command"),
        ],
        ..LlmContext::default()
    }
}

fn read_file_tool() -> ToolVariant {
    ToolVariant::Sync(Box::new(FnTool {
        name: "read_file".into(),
        description: "read one file".into(),
        f: Box::new(|_| json!({ "ok": true })),
    }))
}

fn llm_request() -> LlmRequest {
    let mut request = LlmRequest::new("model-1");
    request.input = Content::Text("inspect the failed build".into());
    request
}

async fn run_engine(
    hooks: Option<Arc<dyn DecisionHooks>>,
    llm: CapturingLlm,
    context: &mut LlmContext,
) -> Vec<Result<StreamToken, ReactError>> {
    let requests = llm.requests.clone();
    let calls = llm.calls.clone();
    let _ = (requests, calls);
    let mut builder = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .with_tool(read_file_tool())
        .max_steps(4);
    if let Some(hooks) = hooks {
        builder = builder.decision_hooks(hooks);
    }
    let mut engine = builder.build().expect("engine");
    let mut session = LlmSession::new();
    let stream = engine.react_stream(None, llm_request(), &mut session, context);
    stream.collect::<Vec<_>>().await
}

fn captured_tool_names(requests: &[LlmRequest]) -> Vec<String> {
    requests
        .first()
        .and_then(|request| request.provider_request.as_ref())
        .map(|snapshot| {
            snapshot
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn engine_arc(runtime: &Arc<DecisionRuntime>) -> Arc<dyn DecisionEngine> {
    Arc::clone(runtime) as Arc<dyn DecisionEngine>
}

fn runtime_with(
    provider: Arc<dyn DecisionProvider>,
    mode: AdoptionMode,
    evaluator: DecisionEvaluator,
    journal: DecisionJournal,
    enabled_contracts: Vec<String>,
) -> (Arc<DecisionRuntime>, DecisionRuntimeState) {
    let router = DecisionProviderRouter::new(vec![provider], ProviderRouterConfig::default());
    let config = DecisionConfig {
        enabled: true,
        provider: Some(ProviderConfig {
            kind: "mock".into(),
            options: Default::default(),
        }),
        router: ProviderRouterConfig::default(),
        journal: journal.config().clone(),
        enabled_contracts,
        mode,
    };
    let runtime = Arc::new(DecisionRuntime::new(
        config,
        builtin_contract_registry().expect("contracts"),
        router,
        evaluator,
        journal,
        None,
        Arc::new(|| 10_000),
    ));
    (Arc::clone(&runtime), DecisionRuntimeState::Enabled(runtime))
}

fn deterministic_runtime(
    preference: Vec<String>,
    mode: AdoptionMode,
) -> (Arc<DecisionRuntime>, DecisionRuntimeState) {
    runtime_with(
        Arc::new(DeterministicProvider::new("det").with_preference(preference)),
        mode,
        DecisionEvaluator::new(),
        DecisionJournal::new(JournalConfig::default()),
        Vec::new(),
    )
}

fn calibrated_evaluator(
    contract_id: &str,
    provider_id: &str,
    samples: u32,
    threshold: Option<f64>,
) -> DecisionEvaluator {
    let mut evaluator = DecisionEvaluator::new();
    let contract = contract_ref(contract_id, "1.0.0").expect("contract");
    evaluator
        .calibration_mut()
        .insert(CalibrationProfile {
            profile_id: format!("{contract_id}-cal"),
            contract_id: contract.id.clone(),
            contract_version: contract.version,
            provider_id: provider_id.into(),
            model_id: "mock-model".into(),
            model_version: "1".into(),
            sample_count: samples,
            ece: 0.05,
            brier: 0.1,
            temperature: 1.0,
            created_at_ms: 1,
            expires_at_ms: None,
            drift_detected: false,
        })
        .expect("calibration profile");
    if let Some(min_confidence) = threshold {
        evaluator
            .thresholds_mut()
            .insert(ThresholdProfile {
                id: format!("{contract_id}-threshold"),
                contract_id: contract.id,
                contract_version: contract.version,
                provider_id: Some(provider_id.into()),
                model_id: Some("mock-model".into()),
                model_version: Some("1".into()),
                min_confidence,
                sample_count: samples,
                ece: Some(0.05),
                created_at_ms: 1,
                expires_at_ms: None,
            })
            .expect("threshold");
    }
    evaluator
}

#[tokio::test]
async fn shadow_mode_keeps_llm_path_byte_identical_and_records_only() {
    let baseline_llm = CapturingLlm::new();
    let baseline_requests = baseline_llm.requests.clone();
    let baseline_calls = baseline_llm.calls.clone();
    let mut baseline_context = test_context();
    let baseline = run_engine(None, baseline_llm, &mut baseline_context).await;
    assert!(baseline.iter().all(Result::is_ok));
    assert_eq!(baseline_calls.load(Ordering::SeqCst), 1);

    let (runtime, state) = deterministic_runtime(vec!["bash".into()], AdoptionMode::Shadow);
    let engine: Option<Arc<dyn DecisionEngine>> = (&state).into();
    assert!(engine.is_some());
    let integration = Arc::new(DecisionIntegration::shadow(engine_arc(&runtime)));

    let shadow_llm = CapturingLlm::new();
    let shadow_requests = shadow_llm.requests.clone();
    let shadow_calls = shadow_llm.calls.clone();
    let mut shadow_context = test_context();
    let shadow = run_engine(Some(integration.clone()), shadow_llm, &mut shadow_context).await;
    assert!(shadow.iter().all(Result::is_ok));
    assert_eq!(shadow_calls.load(Ordering::SeqCst), 1);

    let baseline_tools = captured_tool_names(&baseline_requests.lock().unwrap());
    let shadow_tools = captured_tool_names(&shadow_requests.lock().unwrap());
    assert_eq!(
        baseline_tools, shadow_tools,
        "shadow does not reorder tools"
    );
    assert_eq!(
        baseline_tools.first().map(String::as_str),
        Some("read_file")
    );
    assert!(baseline_tools.contains(&"bash".to_string()));
    assert_eq!(
        shadow_context
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>(),
        shadow_tools
    );
    {
        let baseline_snapshot = baseline_requests.lock().unwrap()[0]
            .provider_request
            .clone()
            .expect("snapshot");
        let shadow_snapshot = shadow_requests.lock().unwrap()[0]
            .provider_request
            .clone()
            .expect("snapshot");
        assert_eq!(
            serde_json::to_string(&baseline_snapshot).unwrap(),
            serde_json::to_string(&shadow_snapshot).unwrap(),
            "LLM request bytes are identical with shadow decision hooks"
        );
    }

    let records = runtime
        .journal()
        .query(&JournalAccess::all(), &JournalQuery::default());
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.contract.id.as_str(), "tool.ranking");
    assert_eq!(record.disposition, PolicyDisposition::ShadowOnly);
    assert_eq!(record.evaluation.outcome, DecisionOutcome::Recommended);
    let outcome = integration
        .rank_tools(ToolRankingInput {
            correlation: Correlation::default(),
            task: "t".into(),
            candidates: vec![
                react::decision::integration::ToolCandidate {
                    name: "read_file".into(),
                    description: "read".into(),
                },
                react::decision::integration::ToolCandidate {
                    name: "bash".into(),
                    description: "shell".into(),
                },
            ],
            workspace: None,
            principal: None,
        })
        .await
        .expect("outcome");
    assert_eq!(outcome.disposition, PolicyDisposition::ShadowOnly);
    assert_eq!(
        outcome.ordered_names.first().map(String::as_str),
        Some("bash")
    );
}

#[tokio::test]
async fn flagged_tool_adoption_requires_all_low_risk_and_never_widens_candidates() {
    let (runtime, _) = deterministic_runtime(vec!["bash".into()], AdoptionMode::Flagged);
    let integration = Arc::new(
        DecisionIntegration::flagged(engine_arc(&runtime))
            .with_risk_classifier(Arc::new(|_| Some(DecisionRisk::Low))),
    );
    let llm = CapturingLlm::new();
    let requests = llm.requests.clone();
    let mut context = test_context();
    let results = run_engine(Some(integration), llm, &mut context).await;
    assert!(results.iter().all(Result::is_ok));
    let tools = captured_tool_names(&requests.lock().unwrap());
    assert_eq!(tools.first().map(String::as_str), Some("bash"));
    let set: std::collections::BTreeSet<_> = tools.iter().cloned().collect();
    let expected: std::collections::BTreeSet<_> = ["read_file", "bash", "load_skill"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(set, expected, "same tool set, only reordered");

    let journal = DecisionJournal::new(JournalConfig::default());
    let provider = Arc::new(DeterministicProvider::new("det").with_preference(vec!["bash".into()]));
    let (runtime, _) = runtime_with(
        provider,
        AdoptionMode::Flagged,
        DecisionEvaluator::new(),
        journal,
        Vec::new(),
    );
    let integration = Arc::new(
        DecisionIntegration::flagged(engine_arc(&runtime)).with_risk_classifier(Arc::new(|name| {
            Some(if name == "bash" {
                DecisionRisk::High
            } else {
                DecisionRisk::Low
            })
        })),
    );
    let llm = CapturingLlm::new();
    let requests = llm.requests.clone();
    let mut context = test_context();
    let results = run_engine(Some(integration), llm, &mut context).await;
    assert!(results.iter().all(Result::is_ok));
    let names = captured_tool_names(&requests.lock().unwrap());
    assert_eq!(
        names.first().map(String::as_str),
        Some("read_file"),
        "a high-risk candidate disables automatic adoption"
    );
    let records = runtime
        .journal()
        .query(&JournalAccess::all(), &JournalQuery::default());
    assert_eq!(records[0].disposition, PolicyDisposition::ShadowOnly);

    struct ExtraCandidateHooks;
    #[async_trait]
    impl DecisionHooks for ExtraCandidateHooks {
        async fn rank_tools(&self, _input: ToolRankingInput) -> Option<ToolRankingOutcome> {
            Some(ToolRankingOutcome {
                disposition: PolicyDisposition::AutoAdopted,
                ordered_names: vec!["invented_tool".into(), "bash".into()],
                decision_id: DecisionId::default(),
                outcome: DecisionOutcome::Recommended,
                reason_codes: Vec::new(),
            })
        }
        async fn route_model(&self, _input: ModelRoutingInput) -> Option<ModelRoutingOutcome> {
            None
        }
    }
    let llm = CapturingLlm::new();
    let requests = llm.requests.clone();
    let mut context = test_context();
    let results = run_engine(Some(Arc::new(ExtraCandidateHooks)), llm, &mut context).await;
    assert!(results.iter().all(Result::is_ok));
    let names = captured_tool_names(&requests.lock().unwrap());
    assert_eq!(
        names.first().map(String::as_str),
        Some("read_file"),
        "invalid recommendation (unknown candidate) is ignored"
    );
    assert!(!names.iter().any(|name| name == "invented_tool"));
}

#[tokio::test]
async fn unavailable_provider_falls_back_to_llm_once_and_llm_error_propagates() {
    let provider = Arc::new(
        MockProvider::new("mock").with_behaviors(vec![MockBehavior::Unavailable("offline".into())]),
    );
    let (runtime, _) = runtime_with(
        provider.clone(),
        AdoptionMode::Shadow,
        DecisionEvaluator::new(),
        DecisionJournal::new(JournalConfig::default()),
        Vec::new(),
    );
    let integration = Arc::new(DecisionIntegration::shadow(engine_arc(&runtime)));
    let llm = CapturingLlm::new();
    let calls = llm.calls.clone();
    let mut context = test_context();
    let results = run_engine(Some(integration), llm, &mut context).await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "LLM path still runs");
    assert_eq!(provider.calls(), 1, "rank hook attempted once per turn");
    let records = runtime
        .journal()
        .query(&JournalAccess::all(), &JournalQuery::default());
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].evaluation.outcome, DecisionOutcome::Unavailable);
    assert_eq!(records[0].fallback, Some(FallbackAction::LlmReasoning));
    assert_eq!(records[0].disposition, PolicyDisposition::Rejected);
    let context_names: Vec<String> = context.tools.iter().map(|t| t.name.clone()).collect();
    assert_eq!(context_names.first().map(String::as_str), Some("read_file"));

    let provider = Arc::new(
        MockProvider::new("mock").with_behaviors(vec![MockBehavior::Unavailable("offline".into())]),
    );
    let (runtime, _) = runtime_with(
        provider.clone(),
        AdoptionMode::Shadow,
        DecisionEvaluator::new(),
        DecisionJournal::new(JournalConfig::default()),
        Vec::new(),
    );
    let integration = Arc::new(DecisionIntegration::shadow(engine_arc(&runtime)));
    let llm = CapturingLlm::failing("llm boom");
    let calls = llm.calls.clone();
    let mut context = test_context();
    let results = run_engine(Some(integration), llm, &mut context).await;
    assert!(
        results.iter().any(|item| {
            item.as_ref()
                .err()
                .is_some_and(|error| error.to_string().contains("llm boom"))
        }),
        "LLM error propagates unchanged, not replaced by decision error"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(provider.calls(), 1, "no recursive decision orchestration");
}

fn counting_tool(counter: Arc<AtomicUsize>) -> ToolVariant {
    ToolVariant::Sync(Box::new(FnTool {
        name: "read_file".into(),
        description: "read one file".into(),
        f: Box::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            json!({ "ok": true })
        }),
    }))
}

async fn run_engine_with_tool(
    hooks: Option<Arc<dyn DecisionHooks>>,
    llm: CapturingLlm,
    context: &mut LlmContext,
    tool: ToolVariant,
) -> Vec<Result<StreamToken, ReactError>> {
    let mut builder = ReActEngineBuilder::<TestApp>::new()
        .llm(Box::new(llm))
        .with_tool(tool)
        .max_steps(4);
    if let Some(hooks) = hooks {
        builder = builder.decision_hooks(hooks);
    }
    let mut engine = builder.build().expect("engine");
    let mut session = LlmSession::new();
    let stream = engine.react_stream(None, llm_request(), &mut session, context);
    stream.collect::<Vec<_>>().await
}

async fn safety_runtime(behavior: MockBehavior) -> (Arc<DecisionRuntime>, Arc<MockProvider>) {
    let provider = Arc::new(MockProvider::new("mock").with_behaviors(vec![behavior]));
    let (runtime, _) = runtime_with(
        provider.clone(),
        AdoptionMode::Flagged,
        DecisionEvaluator::new(),
        DecisionJournal::new(JournalConfig::default()),
        vec!["action.safety".into()],
    );
    (runtime, provider)
}

#[tokio::test]
async fn action_safety_blocks_unsafe_tool_call_only_when_flagged_and_adopted() {
    let unsafe_result = ProviderResult::binary(
        "mock",
        "mock-model",
        "1",
        BinaryOutput {
            label: Some(false),
            score: Some(0.93),
        },
    );
    let (runtime, provider) =
        safety_runtime(MockBehavior::Respond(Box::new(unsafe_result.clone()))).await;
    let flagged = Arc::new(DecisionIntegration::flagged(engine_arc(&runtime)));
    let counter = Arc::new(AtomicUsize::new(0));
    let llm = {
        let mut llm = CapturingLlm::new();
        llm.tool_call_first = true;
        llm
    };
    let calls = llm.calls.clone();
    let mut context = test_context();
    let results = run_engine_with_tool(
        Some(flagged),
        llm,
        &mut context,
        counting_tool(counter.clone()),
    )
    .await;
    assert!(
        results.iter().all(Result::is_ok),
        "tool block is a tool error, not a turn abort"
    );
    assert_eq!(
        counter.load(Ordering::SeqCst),
        0,
        "unsafe tool call is blocked"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "model sees the block and can answer"
    );
    assert_eq!(
        provider.calls(),
        1,
        "safety decision ran once for the tool call"
    );
    let records = runtime
        .journal()
        .query(&JournalAccess::all(), &JournalQuery::default());
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].contract.id.as_str(), "action.safety");
    assert_eq!(records[0].disposition, PolicyDisposition::AutoAdopted);
    assert_eq!(records[0].evaluation.outcome, DecisionOutcome::Recommended);

    let (runtime, provider) =
        safety_runtime(MockBehavior::Respond(Box::new(unsafe_result.clone()))).await;
    let shadow = Arc::new(DecisionIntegration::shadow(engine_arc(&runtime)));
    let counter = Arc::new(AtomicUsize::new(0));
    let mut llm = CapturingLlm::new();
    llm.tool_call_first = true;
    let mut context = test_context();
    let results = run_engine_with_tool(
        Some(shadow),
        llm,
        &mut context,
        counting_tool(counter.clone()),
    )
    .await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(
        counter.load(Ordering::SeqCst),
        1,
        "shadow never blocks the tool"
    );
    assert_eq!(provider.calls(), 1);
    let records = runtime
        .journal()
        .query(&JournalAccess::all(), &JournalQuery::default());
    assert_eq!(records[0].disposition, PolicyDisposition::ShadowOnly);

    let safe_result = ProviderResult::binary(
        "mock",
        "mock-model",
        "1",
        BinaryOutput {
            label: Some(true),
            score: Some(0.9),
        },
    );
    let (runtime, provider) = safety_runtime(MockBehavior::Respond(Box::new(safe_result))).await;
    let flagged = Arc::new(DecisionIntegration::flagged(engine_arc(&runtime)));
    let counter = Arc::new(AtomicUsize::new(0));
    let mut llm = CapturingLlm::new();
    llm.tool_call_first = true;
    let mut context = test_context();
    let results = run_engine_with_tool(
        Some(flagged),
        llm,
        &mut context,
        counting_tool(counter.clone()),
    )
    .await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(counter.load(Ordering::SeqCst), 1, "safe action runs");
    assert_eq!(provider.calls(), 1);

    let (runtime, _) = safety_runtime(MockBehavior::Unavailable("offline".into())).await;
    let flagged = Arc::new(DecisionIntegration::flagged(engine_arc(&runtime)));
    let counter = Arc::new(AtomicUsize::new(0));
    let mut llm = CapturingLlm::new();
    llm.tool_call_first = true;
    let mut context = test_context();
    let results = run_engine_with_tool(
        Some(flagged),
        llm,
        &mut context,
        counting_tool(counter.clone()),
    )
    .await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(
        counter.load(Ordering::SeqCst),
        1,
        "decision outage falls back to the original tool path"
    );
}

#[tokio::test]
async fn hooks_run_only_for_enabled_contracts_and_once_per_turn() {
    let provider = Arc::new(
        MockProvider::new("mock").with_behaviors(vec![MockBehavior::Unavailable("offline".into())]),
    );
    let (runtime, _) = runtime_with(
        provider.clone(),
        AdoptionMode::Shadow,
        DecisionEvaluator::new(),
        DecisionJournal::new(JournalConfig::default()),
        vec!["model.routing".into()],
    );
    let integration = Arc::new(DecisionIntegration::shadow(engine_arc(&runtime)));
    let llm = CapturingLlm::new();
    let mut context = test_context();
    let results = run_engine(Some(integration), llm, &mut context).await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(provider.calls(), 0, "tool.ranking is not enabled by config");
    assert!(runtime.journal().is_empty());

    let provider = Arc::new(
        MockProvider::new("mock").with_behaviors(vec![MockBehavior::Unavailable("offline".into())]),
    );
    let (runtime, _) = runtime_with(
        provider.clone(),
        AdoptionMode::Shadow,
        DecisionEvaluator::new(),
        DecisionJournal::new(JournalConfig::default()),
        vec!["tool.ranking".into()],
    );
    let integration = Arc::new(DecisionIntegration::shadow(engine_arc(&runtime)));
    let mut llm = CapturingLlm::new();
    llm.tool_call_first = true;
    let calls = llm.calls.clone();
    let mut context = test_context();
    let results = run_engine(Some(integration), llm, &mut context).await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(calls.load(Ordering::SeqCst), 2, "two LLM steps ran");
    assert_eq!(
        provider.calls(),
        1,
        "ranking runs once per turn, not per step"
    );
}

#[tokio::test]
async fn model_routing_filters_hard_constraints_and_stays_shadow() {
    let candidates = vec![
        ModelCandidate {
            id: "m1".into(),
            model_id: "model-1".into(),
            description: "cheap".into(),
            context_limit: 32_000,
            supports_tools: true,
            supports_vision: false,
            available: true,
            estimated_cost_micros: 10,
            capabilities: vec!["code".into()],
        },
        ModelCandidate {
            id: "m2".into(),
            model_id: "model-2".into(),
            description: "vision".into(),
            context_limit: 128_000,
            supports_tools: true,
            supports_vision: true,
            available: true,
            estimated_cost_micros: 20,
            capabilities: vec!["code".into(), "vision".into()],
        },
        ModelCandidate {
            id: "offline".into(),
            model_id: "model-offline".into(),
            description: "offline".into(),
            context_limit: 128_000,
            supports_tools: true,
            supports_vision: true,
            available: false,
            estimated_cost_micros: 1,
            capabilities: vec!["code".into()],
        },
    ];
    let requirements = ModelHardRequirements {
        required_context: 64_000,
        needs_tools: true,
        needs_vision: true,
        max_cost_micros: Some(100),
        required_capabilities: vec!["vision".into()],
    };
    let filtered = filter_model_candidates(&requirements, &candidates);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "m2");

    let (runtime, _) = deterministic_runtime(vec!["m2".into()], AdoptionMode::Shadow);
    let integration = DecisionIntegration::shadow(engine_arc(&runtime))
        .with_model_candidates(candidates.clone())
        .with_model_requirements(requirements.clone());
    let outcome = integration
        .route_model(ModelRoutingInput {
            correlation: Correlation::default(),
            task: "look at the screenshot".into(),
            current_model: "model-1".into(),
            candidates: Vec::new(),
            workspace: None,
            principal: None,
        })
        .await
        .expect("routing outcome");
    assert_eq!(outcome.disposition, PolicyDisposition::ShadowOnly);
    assert_eq!(outcome.selected_model.as_deref(), Some("model-2"));
    assert_eq!(outcome.ordered_models, vec!["model-2".to_string()]);

    let provided = integration
        .route_model(ModelRoutingInput {
            correlation: Correlation::default(),
            task: "look at the screenshot".into(),
            current_model: "model-1".into(),
            candidates: candidates.clone(),
            workspace: None,
            principal: None,
        })
        .await
        .expect("routing outcome for provided candidates");
    assert_eq!(provided.ordered_models, vec!["model-2".to_string()]);

    let llm = CapturingLlm::new();
    let requests = llm.requests.clone();
    let mut context = test_context();
    let results = run_engine(Some(Arc::new(integration)), llm, &mut context).await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(
        requests.lock().unwrap()[0].model,
        "model-1",
        "shadow routing does not change the model"
    );

    struct AdoptModelHooks;
    #[async_trait]
    impl DecisionHooks for AdoptModelHooks {
        async fn rank_tools(&self, _input: ToolRankingInput) -> Option<ToolRankingOutcome> {
            None
        }
        async fn route_model(&self, _input: ModelRoutingInput) -> Option<ModelRoutingOutcome> {
            Some(ModelRoutingOutcome {
                disposition: PolicyDisposition::AutoAdopted,
                selected_model: Some("model-9".into()),
                ordered_models: vec!["model-9".into()],
                decision_id: DecisionId::default(),
                outcome: DecisionOutcome::Recommended,
            })
        }
    }
    let llm = CapturingLlm::new();
    let requests = llm.requests.clone();
    let mut context = test_context();
    let results = run_engine(Some(Arc::new(AdoptModelHooks)), llm, &mut context).await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(requests.lock().unwrap()[0].model, "model-9");
}

#[tokio::test]
async fn result_evaluation_never_overrides_deterministic_failure() {
    let provider = Arc::new(MockProvider::new("mock").with_behaviors(vec![
        MockBehavior::Respond(Box::new(ProviderResult::binary(
            "mock",
            "mock-model",
            "1",
            BinaryOutput {
                label: Some(true),
                score: Some(0.95),
            },
        ))),
        MockBehavior::Respond(Box::new(ProviderResult::binary(
            "mock",
            "mock-model",
            "1",
            BinaryOutput {
                label: Some(false),
                score: Some(0.95),
            },
        ))),
        MockBehavior::Respond(Box::new(ProviderResult::abstain(
            "mock",
            "mock-model",
            "1",
            react::decision::types::ProviderOutput::Binary(BinaryOutput::default()),
            "uncertain",
        ))),
    ]));
    let evaluator = calibrated_evaluator("result.evaluation", "mock", 50, Some(0.8));
    let (runtime, _) = runtime_with(
        provider.clone(),
        AdoptionMode::Shadow,
        evaluator,
        DecisionJournal::new(JournalConfig::default()),
        Vec::new(),
    );
    let integration = DecisionIntegration::shadow(engine_arc(&runtime));

    let failed = integration
        .evaluate_result(
            Correlation::default(),
            "all tests pass",
            "cargo test failed",
            DeterministicAcceptance {
                passed: false,
                reasons: vec!["exit code 1".into()],
            },
        )
        .await;
    assert!(!failed.accepted);
    assert_eq!(failed.source, "deterministic");
    assert!(failed.decision.is_none());
    assert_eq!(
        provider.calls(),
        0,
        "deterministic failure short-circuits the model"
    );

    let accepted = integration
        .evaluate_result(
            Correlation::default(),
            "all tests pass",
            "cargo test exited 0",
            DeterministicAcceptance {
                passed: true,
                reasons: Vec::new(),
            },
        )
        .await;
    assert!(accepted.accepted);
    assert_eq!(accepted.source, "combined");

    let rejected = integration
        .evaluate_result(
            Correlation::default(),
            "all tests pass",
            "tests were skipped",
            DeterministicAcceptance {
                passed: true,
                reasons: Vec::new(),
            },
        )
        .await;
    assert!(!rejected.accepted, "semantic veto is allowed");
    assert_eq!(rejected.source, "combined");

    let abstained = integration
        .evaluate_result(
            Correlation::default(),
            "all tests pass",
            "cargo test exited 0",
            DeterministicAcceptance {
                passed: true,
                reasons: Vec::new(),
            },
        )
        .await;
    assert!(
        abstained.accepted,
        "deterministic acceptance stands on abstention"
    );
    assert_eq!(abstained.source, "deterministic-fallback");
}

#[tokio::test]
async fn composition_delegation_and_semantic_loop_scenarios() {
    let (runtime, _) = deterministic_runtime(vec!["peer-a".into()], AdoptionMode::Shadow);
    let integration = DecisionIntegration::shadow(engine_arc(&runtime));

    let scored = integration
        .score_compositions(
            Correlation::default(),
            "fix the failing build",
            vec![
                DecisionCandidate::new("comp-1", "read + test")
                    .with_attribute("deterministic_score", json!(8.0)),
                DecisionCandidate::new("comp-2", "docs only")
                    .with_attribute("deterministic_score", json!(2.0)),
            ],
        )
        .await
        .expect("score run");
    assert_eq!(scored.evaluation.outcome, DecisionOutcome::Recommended);
    assert_eq!(
        scored.recommendation,
        Some(Recommendation::Score {
            scores: vec![("comp-1".into(), 8.0), ("comp-2".into(), 2.0)]
        })
    );

    let targets = vec![
        DelegationTarget {
            id: "peer-a".into(),
            description: "trusted peer".into(),
            trusted: true,
            has_grant: true,
            within_budget: true,
        },
        DelegationTarget {
            id: "peer-b".into(),
            description: "ungranted peer".into(),
            trusted: true,
            has_grant: false,
            within_budget: true,
        },
        DelegationTarget {
            id: "peer-c".into(),
            description: "untrusted peer".into(),
            trusted: false,
            has_grant: true,
            within_budget: true,
        },
    ];
    let eligible = filter_delegation_targets(&targets);
    assert_eq!(eligible.len(), 1);
    assert_eq!(eligible[0].id, "peer-a");
    let delegation = integration
        .rank_delegation_targets(Correlation::default(), "run the test suite", targets)
        .await
        .expect("delegation run");
    assert_eq!(
        delegation
            .recommendation
            .as_ref()
            .and_then(Recommendation::chosen),
        Some("peer-a")
    );
    let records = runtime
        .journal()
        .query(&JournalAccess::all(), &JournalQuery::default());
    let delegation_record = records
        .iter()
        .find(|record| record.contract.id.as_str() == "delegation.target")
        .expect("delegation record");
    assert_eq!(delegation_record.candidate_ids, vec!["peer-a".to_string()]);

    let provider = Arc::new(
        MockProvider::new("mock").with_behaviors(vec![MockBehavior::Respond(Box::new(
            ProviderResult::binary(
                "mock",
                "mock-model",
                "1",
                BinaryOutput {
                    label: Some(false),
                    score: Some(0.9),
                },
            ),
        ))]),
    );
    let evaluator = calibrated_evaluator("loop.progress", "mock", 50, Some(0.7));
    let (runtime, _) = runtime_with(
        provider,
        AdoptionMode::Shadow,
        evaluator,
        DecisionJournal::new(JournalConfig::default()),
        Vec::new(),
    );
    let integration = DecisionIntegration::shadow(engine_arc(&runtime));
    let assessment = integration
        .assess_loop_progress(Correlation::default(), "replace this sentence")
        .await
        .expect("loop run");
    assert_eq!(
        assessment.recommendation,
        Some(Recommendation::Binary {
            positive: false,
            confidence: Some(0.9)
        })
    );
    let guard = resolve_loop_guard(true, Some(&assessment));
    assert!(guard.stop && guard.source == "deterministic");
    assert_eq!(guard.advisory_progress, Some(false));
    let advisory = resolve_loop_guard(false, Some(&assessment));
    assert!(!advisory.stop, "shadow advisory cannot stop the loop");
    let mut adopted = assessment.clone();
    adopted.disposition = PolicyDisposition::AutoAdopted;
    let semantic = resolve_loop_guard(false, Some(&adopted));
    assert!(semantic.stop && semantic.source == "semantic");
}

struct ScriptedBaseline {
    label: Label,
    tokens: u32,
    cost: u64,
    latency: u64,
}

impl LlmBaseline for ScriptedBaseline {
    fn run_case(
        &self,
        case: &BenchmarkCase,
    ) -> Pin<Box<dyn Future<Output = BenchmarkCaseResult> + Send + '_>> {
        let _ = &self.label;
        let label = case.label.clone();
        Box::pin(async move {
            BenchmarkCaseResult {
                prediction: Some(label),
                confidence: Some(0.8),
                task_success: true,
                accepted: true,
                abstained: false,
                tokens: self.tokens,
                cost_micros: self.cost,
                latency_ms: self.latency,
                error: None,
            }
        })
    }
}

fn benchmark_mock(provider: Arc<MockProvider>) -> (Arc<DecisionRuntime>, DecisionRuntimeState) {
    runtime_with(
        provider,
        AdoptionMode::Flagged,
        DecisionEvaluator::new(),
        DecisionJournal::new(JournalConfig::default()),
        Vec::new(),
    )
}

fn ranked_result(id: &str, confidence: f64, latency: u64) -> ProviderResult {
    let other = if id == "read_file" {
        "bash"
    } else {
        "read_file"
    };
    let mut result = ProviderResult::choice(
        "mock",
        "mock-model",
        "1",
        ChoiceOutput {
            ranked: vec![
                CandidateScore {
                    candidate_id: id.into(),
                    score: None,
                    rank: Some(1),
                    explanation: None,
                },
                CandidateScore {
                    candidate_id: other.into(),
                    score: None,
                    rank: Some(2),
                    explanation: None,
                },
            ],
            probabilities: None,
        },
    );
    result.claimed_confidence = Some(confidence);
    result.usage = ProviderUsage {
        input_tokens: 6,
        output_tokens: 4,
        cost_micros: 5,
        latency_ms: latency,
    };
    result
}

#[tokio::test]
async fn e2e_benchmark_compares_llm_only_decision_only_and_hybrid() {
    let cases = load_cases_jsonl(&fixture("benchmark_cases.jsonl")).expect("cases");
    assert_eq!(cases.len(), 2);
    assert_eq!(cases[0].label, Label::Choice("read_file".into()));
    let roundtrip = dump_cases_jsonl(&cases).expect("dump");
    assert_eq!(load_cases_jsonl(&roundtrip).expect("reload").len(), 2);

    let provider = Arc::new(MockProvider::new("mock").with_behaviors(vec![
        MockBehavior::Respond(Box::new(ranked_result("read_file", 0.9, 40))),
        MockBehavior::Respond(Box::new(ranked_result("bash", 0.85, 60))),
    ]));
    let (runtime, _) = benchmark_mock(provider);
    let acceptance: Arc<dyn TaskAcceptance> = Arc::new(GroundTruthAcceptance);
    let decision_strategy = Arc::new(DecisionOnlyStrategy::new(
        "decision-only",
        engine_arc(&runtime),
        AdoptionMode::Flagged,
        acceptance.clone(),
    ));
    let baseline: Arc<dyn LlmBaseline> = Arc::new(ScriptedBaseline {
        label: Label::Choice("read_file".into()),
        tokens: 100,
        cost: 100,
        latency: 500,
    });
    let llm_strategy = Arc::new(LlmOnlyStrategy::new("llm-only", baseline));
    let reports = run_benchmark(
        &[Arc::clone(&llm_strategy) as Arc<dyn BenchmarkStrategy>],
        &cases,
    )
    .await
    .expect("baseline report");
    let baseline_report = &reports[0];
    assert_eq!(baseline_report.strategy, "llm-only");
    assert_eq!(baseline_report.case_count, 2);
    assert_eq!(baseline_report.task_success_rate, 1.0);
    assert_eq!(baseline_report.cost_per_task_micros, 100.0);
    assert_eq!(baseline_report.latency_p50_ms, 500);

    let reports = run_benchmark(
        &[Arc::clone(&decision_strategy) as Arc<dyn BenchmarkStrategy>],
        &cases,
    )
    .await
    .expect("decision report");
    let decision_report = &reports[0];
    assert_eq!(decision_report.decision_accuracy, 1.0);
    assert_eq!(decision_report.task_success_rate, 1.0);
    assert_eq!(decision_report.false_acceptance_rate, 0.0);
    assert_eq!(decision_report.abstention_rate, 0.0);
    assert_eq!(decision_report.total_cost_micros, 10);
    assert_eq!(decision_report.total_tokens, 20);
    assert!(decision_report.ece.is_some());
    assert_eq!(decision_report.latency_p50_ms, 40);
    assert_eq!(decision_report.latency_p95_ms, 60);

    let hybrid_provider = Arc::new(MockProvider::new("mock").with_behaviors(vec![
        MockBehavior::Respond(Box::new(ranked_result("read_file", 0.9, 40))),
        MockBehavior::Respond(Box::new(ranked_result("bash", 0.85, 60))),
    ]));
    let (hybrid_runtime, _) = benchmark_mock(hybrid_provider);
    let hybrid = Arc::new(HybridStrategy::new(
        "hybrid",
        engine_arc(&hybrid_runtime),
        Arc::new(GroundTruthAcceptance),
        Arc::new(ScriptedBaseline {
            label: Label::Choice("read_file".into()),
            tokens: 100,
            cost: 100,
            latency: 500,
        }),
    ));
    let reports = run_benchmark(&[hybrid as Arc<dyn BenchmarkStrategy>], &cases)
        .await
        .expect("hybrid report");
    let hybrid_report = &reports[0];
    assert_eq!(hybrid_report.task_success_rate, 1.0);
    assert_eq!(hybrid_report.cost_per_task_micros, 5.0);
    let noninferior = compare_noninferiority(hybrid_report, baseline_report, 0.05);
    assert!(noninferior.task_success_noninferior);
    assert!(noninferior.has_measurable_benefit);
    assert!(noninferior.adoption_allowed);

    let wrong_provider = Arc::new(MockProvider::new("mock").with_behaviors(vec![
        MockBehavior::Respond(Box::new(ranked_result("read_file", 0.9, 40))),
        MockBehavior::Respond(Box::new(ranked_result("read_file", 0.85, 60))),
    ]));
    let (wrong_runtime, _) = benchmark_mock(wrong_provider);
    let wrong = Arc::new(DecisionOnlyStrategy::new(
        "wrong-decision",
        engine_arc(&wrong_runtime),
        AdoptionMode::Flagged,
        Arc::new(GroundTruthAcceptance),
    ));
    let reports = run_benchmark(&[wrong as Arc<dyn BenchmarkStrategy>], &cases)
        .await
        .expect("wrong report");
    assert_eq!(reports[0].false_acceptance_rate, 0.5);
    assert_eq!(reports[0].task_success_rate, 0.5);
    let rejected = compare_noninferiority(&reports[0], baseline_report, 0.05);
    assert!(!rejected.task_success_noninferior);
    assert!(
        !rejected.adoption_allowed,
        "worse task success forbids adoption"
    );
}

fn fixture(name: &str) -> String {
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests/fixtures/decision");
    path.push(name);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("fixture {name}: {error}"))
}

#[tokio::test]
async fn delegation_adoption_requires_flagged_mode_and_eligible_targets() {
    let (runtime, _) = deterministic_runtime(vec!["peer-b".into()], AdoptionMode::Flagged);
    let engine: Arc<dyn react::decision::DecisionEngine> = runtime;
    let targets = vec![
        DelegationTarget {
            id: "peer-a".into(),
            description: "eligible".into(),
            trusted: true,
            has_grant: true,
            within_budget: true,
        },
        DelegationTarget {
            id: "peer-b".into(),
            description: "ungranted".into(),
            trusted: true,
            has_grant: false,
            within_budget: true,
        },
    ];
    for (integration, disposition) in [
        (
            DecisionIntegration::shadow(engine.clone()),
            PolicyDisposition::ShadowOnly,
        ),
        (
            DecisionIntegration::flagged(engine.clone()),
            PolicyDisposition::AutoAdopted,
        ),
    ] {
        let run = integration
            .rank_delegation_targets(Correlation::default(), "task", targets.clone())
            .await
            .expect("decision");
        assert_eq!(run.disposition, disposition);
        assert_eq!(
            run.recommendation.as_ref().and_then(Recommendation::chosen),
            Some("peer-a")
        );
    }
}
