//! Decision Intelligence runtime tests: domain, contracts, providers,
//! evaluation, calibration, journal, config gating, Jev adapter, engine hooks
//! and benchmarks.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use react::decision::adapters::http_json::{
    HttpJsonAdapter, HttpJsonProviderAdapter, MockJsonHttpTransport,
};
use react::decision::adapters::jev::{JevAdapter, JevProviderAdapter, MockJevTransport};
use react::decision::adapters::systemone::{
    SystemOneAdapter, SystemOneOptions, SystemOneProviderAdapter,
};
use react::decision::calibration::{
    CalibrationProfile, CalibrationSample, CalibrationTable, ThresholdFitConstraints,
    ThresholdProfile, ThresholdTable, fit_threshold,
};
use react::decision::config::{
    DecisionConfig, DecisionConfigError, DecisionProviderAdapter, DecisionProviderRegistry,
    DeterministicProviderAdapter, ProviderConfig,
};
use react::decision::context::{DecisionContextBuilder, TrustLabel};
use react::decision::contract::{
    AbstentionPolicy, ContractPolicy, ContractStatus, DecisionContract, DecisionContractRegistry,
    ErrorCost, ScoreSemantics,
};
use react::decision::evaluator::{AdoptionMode, DecisionEvaluator, FallbackState};
use react::decision::journal::{JournalAccess, JournalConfig, JournalQuery};
use react::decision::orchestrator::{
    DecisionRuntime, builtin_contract_registry, contract_ref, system_clock_ms,
};
use react::decision::provider::{
    CancelToken, DecisionProvider, DecisionProviderRouter, DeterministicProvider, MockBehavior,
    MockProvider, ProviderCapabilities, ProviderError, ProviderHealth, ProviderRouterConfig,
};
use react::decision::types::{
    BinaryOutput, CalibrationStatus, CandidateScore, ChoiceOutput, ContractRef, Correlation,
    DataClassification, DecisionBudget, DecisionCandidate, DecisionContractId,
    DecisionContractVersion, DecisionError, DecisionOutcome, DecisionRequest, DecisionRequestId,
    DecisionRisk, DecisionType, FallbackAction, PolicyDisposition, ProviderOutput, ProviderResult,
    ReasonCode, Recommendation, ScoreOutput,
};
use react::decision::{DecisionContext, DecisionJournal};

fn fixture(name: &str) -> String {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests/fixtures/decision");
    path.push(name);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("fixture {name}: {error}"))
}

fn base_policy() -> ContractPolicy {
    ContractPolicy {
        allows_auto_adoption: false,
        min_evidence_samples: 2,
        error_cost: ErrorCost::Medium,
        required_capabilities: Vec::new(),
        fallback: FallbackAction::LlmReasoning,
        abstention: AbstentionPolicy {
            min_confidence: None,
            require_calibration: false,
            escalate_on_low_confidence: false,
        },
        allowed_providers: None,
        max_candidates: Some(16),
        allow_partial: false,
        max_data_classification: DataClassification::Confidential,
    }
}

fn choice_contract(semantics: ScoreSemantics, policy: ContractPolicy) -> DecisionContract {
    DecisionContract {
        id: DecisionContractId::new("test.choice").expect("id"),
        version: DecisionContractVersion::new(1, 0, 0),
        decision_type: DecisionType::Choice,
        description: "test choice".into(),
        input_schema: Some(json!({
            "type": "object",
            "required": ["task"],
            "properties": { "task": { "type": "string" } }
        })),
        score_semantics: semantics,
        rubric: Vec::new(),
        policy,
    }
}

fn request_for(contract: &DecisionContract, ids: &[&str]) -> DecisionRequest {
    DecisionRequest::choice(
        ContractRef {
            id: contract.id.clone(),
            version: contract.version,
        },
        contract.decision_type,
        json!({ "task": "pick one" }),
        ids.iter()
            .map(|id| DecisionCandidate::new(*id, format!("candidate {id}")))
            .collect(),
    )
}

fn choice_result(contract: &DecisionContract, ids_and_probs: &[(&str, f64)]) -> ProviderResult {
    let mut result = ProviderResult::choice(
        "mock",
        "mock-model",
        "1",
        ChoiceOutput {
            ranked: ids_and_probs
                .iter()
                .enumerate()
                .map(|(index, (id, _))| CandidateScore {
                    candidate_id: (*id).into(),
                    score: None,
                    rank: Some(index as u32 + 1),
                    explanation: None,
                })
                .collect(),
            probabilities: matches!(contract.score_semantics, ScoreSemantics::Probability).then(
                || {
                    ids_and_probs
                        .iter()
                        .map(|(id, p)| react::decision::types::ProbabilityEntry {
                            candidate_id: (*id).into(),
                            probability: *p,
                        })
                        .collect()
                },
            ),
        },
    );
    result.claimed_confidence = ids_and_probs
        .iter()
        .map(|(_, p)| *p)
        .fold(None, |acc: Option<f64>, p| {
            Some(acc.map_or(p, |a| a.max(p)))
        });
    result
}

fn evaluator_with_profiles(
    contract: &DecisionContract,
    provider_id: &str,
    model_id: &str,
    model_version: &str,
    samples: u32,
    temperature: f64,
    threshold: Option<f64>,
) -> DecisionEvaluator {
    let mut evaluator = DecisionEvaluator::new();
    evaluator
        .calibration_mut()
        .insert(CalibrationProfile {
            profile_id: "cal-test".into(),
            contract_id: contract.id.clone(),
            contract_version: contract.version,
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            model_version: model_version.into(),
            sample_count: samples,
            ece: 0.05,
            brier: 0.1,
            temperature,
            created_at_ms: 1,
            expires_at_ms: None,
            drift_detected: false,
        })
        .expect("profile");
    if let Some(min_confidence) = threshold {
        evaluator
            .thresholds_mut()
            .insert(ThresholdProfile {
                id: "threshold-test".into(),
                contract_id: contract.id.clone(),
                contract_version: contract.version,
                provider_id: Some(provider_id.into()),
                model_id: Some(model_id.into()),
                model_version: Some(model_version.into()),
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

#[test]
fn domain_serde_roundtrip_and_unknown_field_policy() {
    let contract = choice_contract(ScoreSemantics::Probability, base_policy());
    let request = request_for(&contract, &["read_file", "bash"])
        .with_correlation(Correlation {
            trace_id: Some("trace-1".into()),
            task_id: Some("task-1".into()),
            ..Correlation::default()
        })
        .with_data_classification(DataClassification::Internal);
    let encoded = serde_json::to_value(&request).expect("serialize request");
    let decoded: DecisionRequest = serde_json::from_value(encoded.clone()).expect("deserialize");
    assert_eq!(decoded, request);

    let mut with_unknown = encoded.clone();
    with_unknown
        .as_object_mut()
        .expect("object")
        .insert("unexpected".into(), json!(true));
    assert!(
        serde_json::from_value::<DecisionRequest>(with_unknown).is_err(),
        "domain requests reject unknown fields"
    );

    let result = ProviderResult::choice(
        "mock",
        "model",
        "1",
        ChoiceOutput {
            ranked: vec![CandidateScore::scored("a", 0.5)],
            probabilities: None,
        },
    );
    let mut wire = serde_json::to_value(&result).expect("serialize result");
    wire.as_object_mut()
        .expect("object")
        .insert("future_field".into(), json!("ignored"));
    let decoded: ProviderResult = serde_json::from_value(wire).expect("forward compatible");
    assert_eq!(decoded.provider_id, "mock");

    assert_eq!(
        "2.3.4".parse::<DecisionContractVersion>().expect("version"),
        DecisionContractVersion::new(2, 3, 4)
    );
    assert!("not-a-version".parse::<DecisionContractVersion>().is_err());
    assert!(DecisionContractId::new("  ").is_err());

    let evaluation = react::decision::types::DecisionEvaluation {
        schema_valid: true,
        calibration: CalibrationStatus::Uncalibrated,
        threshold_profile: None,
        reason_codes: vec![ReasonCode::LowConfidence],
        calibrated_confidence: None,
        outcome: DecisionOutcome::Abstained,
    };
    let roundtrip: react::decision::types::DecisionEvaluation =
        serde_json::from_value(serde_json::to_value(&evaluation).expect("eval")).expect("eval");
    assert_eq!(roundtrip, evaluation);
}

#[test]
fn contract_registry_lifecycle_and_versioning() {
    let mut registry = DecisionContractRegistry::new();
    let contract = choice_contract(ScoreSemantics::RankOnly, base_policy());
    registry.register(contract.clone()).expect("register");
    assert_eq!(
        registry.status(&contract.id, contract.version),
        Some(ContractStatus::Active)
    );
    assert!(registry.register(contract.clone()).is_err(), "duplicate");

    registry
        .set_status(&contract.id, contract.version, ContractStatus::Deprecated)
        .expect("deprecate");
    assert!(
        registry
            .resolve(&contract_ref("test.choice", "1.0.0").expect("ref"))
            .is_ok()
    );

    registry
        .set_status(&contract.id, contract.version, ContractStatus::Retired)
        .expect("retire");
    assert!(
        registry
            .resolve(&contract_ref("test.choice", "1.0.0").expect("ref"))
            .is_err(),
        "retired contracts are rejected"
    );
    assert!(
        registry
            .resolve(&contract_ref("test.choice", "9.9.9").expect("ref"))
            .is_err(),
        "unknown versions are rejected"
    );

    let bad = DecisionContract {
        decision_type: DecisionType::Binary,
        score_semantics: ScoreSemantics::Probability,
        ..contract.clone()
    };
    assert!(registry.register(bad).is_err(), "semantics must match type");

    let registry = builtin_contract_registry().expect("builtins");
    for id in [
        "tool.ranking",
        "model.routing",
        "composition.suitability",
        "result.evaluation",
        "delegation.target",
        "loop.progress",
    ] {
        assert!(
            registry
                .resolve(&contract_ref(id, "1.0.0").expect("ref"))
                .is_ok()
        );
    }
}

#[test]
fn choice_validation_rejects_malformed_outputs_safely() {
    let evaluator = DecisionEvaluator::new();
    let contract = choice_contract(ScoreSemantics::Probability, base_policy());
    let request = request_for(&contract, &["a", "b"]);

    let unknown = evaluator.evaluate(
        &request,
        &contract,
        &choice_result(&contract, &[("x", 0.6), ("a", 0.4)]),
        0,
    );
    assert_eq!(unknown.evaluation.outcome, DecisionOutcome::InvalidResult);
    assert!(
        unknown
            .evaluation
            .reason_codes
            .contains(&ReasonCode::UnknownCandidate)
    );

    let duplicate = evaluator.evaluate(
        &request,
        &contract,
        &ProviderResult::choice(
            "mock",
            "m",
            "1",
            ChoiceOutput {
                ranked: vec![
                    CandidateScore::scored("a", 0.5),
                    CandidateScore::scored("a", 0.5),
                ],
                probabilities: None,
            },
        ),
        0,
    );
    assert!(
        duplicate
            .evaluation
            .reason_codes
            .contains(&ReasonCode::DuplicateCandidate)
    );

    let missing = evaluator.evaluate(
        &request,
        &contract,
        &choice_result(&contract, &[("a", 1.0)]),
        0,
    );
    assert!(
        missing
            .evaluation
            .reason_codes
            .contains(&ReasonCode::MissingCandidate)
    );

    let nan = evaluator.evaluate(
        &request,
        &contract,
        &ProviderResult::choice(
            "mock",
            "m",
            "1",
            ChoiceOutput {
                ranked: vec![CandidateScore::scored("a", f64::NAN)],
                probabilities: Some(vec![
                    react::decision::types::ProbabilityEntry {
                        candidate_id: "a".into(),
                        probability: f64::NAN,
                    },
                    react::decision::types::ProbabilityEntry {
                        candidate_id: "b".into(),
                        probability: 0.5,
                    },
                ]),
            },
        ),
        0,
    );
    assert!(
        nan.evaluation
            .reason_codes
            .contains(&ReasonCode::NonFiniteValue)
    );

    let mut out_of_range_result = choice_result(&contract, &[("a", 1.5), ("b", -0.5)]);
    out_of_range_result.claimed_confidence = None;
    let out_of_range = evaluator.evaluate(&request, &contract, &out_of_range_result, 0);
    assert!(
        out_of_range
            .evaluation
            .reason_codes
            .contains(&ReasonCode::OutOfRange)
    );
    assert!(
        out_of_range
            .evaluation
            .reason_codes
            .contains(&ReasonCode::InvalidDistribution)
    );

    let bad_distribution = evaluator.evaluate(
        &request,
        &contract,
        &choice_result(&contract, &[("a", 0.7), ("b", 0.7)]),
        0,
    );
    assert!(
        bad_distribution
            .evaluation
            .reason_codes
            .contains(&ReasonCode::InvalidDistribution)
    );

    let wrong_type = evaluator.evaluate(
        &request,
        &contract,
        &ProviderResult::binary(
            "mock",
            "m",
            "1",
            BinaryOutput {
                label: Some(true),
                score: Some(0.9),
            },
        ),
        0,
    );
    assert!(
        wrong_type
            .evaluation
            .reason_codes
            .contains(&ReasonCode::TypeMismatch)
    );

    let mut bad_protocol = choice_result(&contract, &[("a", 0.6), ("b", 0.4)]);
    bad_protocol.protocol_version = 99;
    let mismatch = evaluator.evaluate(&request, &contract, &bad_protocol, 0);
    assert!(
        mismatch
            .evaluation
            .reason_codes
            .contains(&ReasonCode::ProtocolMismatch)
    );

    let valid = evaluator.evaluate(
        &request,
        &contract,
        &choice_result(&contract, &[("a", 0.6), ("b", 0.4)]),
        0,
    );
    assert_eq!(valid.evaluation.outcome, DecisionOutcome::Recommended);
    assert_eq!(
        valid
            .recommendation
            .as_ref()
            .and_then(Recommendation::chosen),
        Some("a")
    );

    let rank_only = choice_contract(ScoreSemantics::RankOnly, base_policy());
    let rank_request = request_for(&rank_only, &["a", "b"]);
    let fake_probability = evaluator.evaluate(
        &rank_request,
        &rank_only,
        &ProviderResult::choice(
            "mock",
            "m",
            "1",
            ChoiceOutput {
                ranked: vec![CandidateScore {
                    candidate_id: "a".into(),
                    score: None,
                    rank: Some(1),
                    explanation: None,
                }],
                probabilities: Some(vec![react::decision::types::ProbabilityEntry {
                    candidate_id: "a".into(),
                    probability: 1.0,
                }]),
            },
        ),
        0,
    );
    assert_eq!(
        fake_probability.evaluation.outcome,
        DecisionOutcome::InvalidResult,
        "rank-only output cannot claim probabilities"
    );

    let mut partial_policy = base_policy();
    partial_policy.allow_partial = true;
    let partial_contract = choice_contract(ScoreSemantics::Probability, partial_policy);
    let partial_request = request_for(&partial_contract, &["a", "b"]);
    let partial = evaluator.evaluate(
        &partial_request,
        &partial_contract,
        &choice_result(&partial_contract, &[("a", 1.0)]),
        0,
    );
    assert_eq!(partial.evaluation.outcome, DecisionOutcome::Recommended);
    let Some(Recommendation::Choice { ranked, .. }) = partial.recommendation else {
        panic!("choice recommendation");
    };
    assert_eq!(ranked, vec!["a".to_string(), "b".to_string()]);

    let score_contract = DecisionContract {
        id: DecisionContractId::new("test.score").expect("id"),
        version: DecisionContractVersion::new(1, 0, 0),
        decision_type: DecisionType::Score,
        description: "score".into(),
        input_schema: None,
        score_semantics: ScoreSemantics::BoundedScore {
            min: 0.0,
            max: 10.0,
        },
        rubric: Vec::new(),
        policy: base_policy(),
    };
    let score_request = request_for(&score_contract, &["a", "b"]);
    let score = evaluator.evaluate(
        &score_request,
        &score_contract,
        &ProviderResult::score(
            "mock",
            "m",
            "1",
            ScoreOutput {
                scored: vec![
                    CandidateScore {
                        candidate_id: "a".into(),
                        score: Some(3.0),
                        rank: None,
                        explanation: None,
                    },
                    CandidateScore {
                        candidate_id: "b".into(),
                        score: Some(7.5),
                        rank: None,
                        explanation: None,
                    },
                ],
            },
        ),
        0,
    );
    assert_eq!(score.evaluation.outcome, DecisionOutcome::Recommended);
    let Some(Recommendation::Score { scores }) = score.recommendation else {
        panic!("score recommendation");
    };
    assert_eq!(
        scores[0],
        ("b".to_string(), 7.5),
        "score stays ordinal, sorted desc"
    );

    let out_of_bounds_score = evaluator.evaluate(
        &score_request,
        &score_contract,
        &ProviderResult::score(
            "mock",
            "m",
            "1",
            ScoreOutput {
                scored: vec![
                    CandidateScore {
                        candidate_id: "a".into(),
                        score: Some(30.0),
                        rank: None,
                        explanation: None,
                    },
                    CandidateScore {
                        candidate_id: "b".into(),
                        score: Some(7.5),
                        rank: None,
                        explanation: None,
                    },
                ],
            },
        ),
        0,
    );
    assert!(
        out_of_bounds_score
            .evaluation
            .reason_codes
            .contains(&ReasonCode::OutOfRange)
    );

    let binary_contract = DecisionContract {
        id: DecisionContractId::new("test.binary").expect("id"),
        version: DecisionContractVersion::new(1, 0, 0),
        decision_type: DecisionType::Binary,
        description: "binary".into(),
        input_schema: None,
        score_semantics: ScoreSemantics::BinaryProbability,
        rubric: Vec::new(),
        policy: base_policy(),
    };
    let binary_request = request_for(&binary_contract, &["result"]);
    let binary = evaluator.evaluate(
        &binary_request,
        &binary_contract,
        &ProviderResult::binary(
            "mock",
            "m",
            "1",
            BinaryOutput {
                label: Some(true),
                score: Some(0.9),
            },
        ),
        0,
    );
    assert_eq!(
        binary.recommendation,
        Some(Recommendation::Binary {
            positive: true,
            confidence: Some(0.9)
        })
    );
}

#[tokio::test]
async fn router_handles_timeout_cancel_health_budget_and_generation_pinning() {
    let contract = choice_contract(ScoreSemantics::RankOnly, base_policy());
    let request = request_for(&contract, &["a", "b"]);
    let good = choice_result(&contract, &[("a", 0.8), ("b", 0.2)]);

    let timeout_provider = MockProvider::new("slow").with_behaviors(vec![MockBehavior::Sleep(
        Duration::from_millis(200),
        Box::new(good.clone()),
    )]);
    let router = DecisionProviderRouter::new(
        vec![Arc::new(timeout_provider)],
        ProviderRouterConfig {
            default_deadline_ms: 30,
            max_attempts: 0,
        },
    );
    let cancel = CancelToken::new();
    assert_eq!(
        router.execute(&request, &contract, &cancel).await.err(),
        Some(DecisionError::Timeout)
    );

    let budget_request = request.clone().with_budget(DecisionBudget {
        max_latency_ms: Some(10),
        ..DecisionBudget::default()
    });
    let budget_router = DecisionProviderRouter::new(
        vec![Arc::new(MockProvider::new("slow").with_behaviors(vec![
            MockBehavior::Sleep(Duration::from_millis(100), Box::new(good.clone())),
        ]))],
        ProviderRouterConfig {
            default_deadline_ms: 5_000,
            max_attempts: 0,
        },
    );
    assert_eq!(
        budget_router
            .execute(&budget_request, &contract, &CancelToken::new())
            .await
            .err(),
        Some(DecisionError::Timeout)
    );

    let slow = MockProvider::new("cancellable").with_behaviors(vec![MockBehavior::Sleep(
        Duration::from_millis(500),
        Box::new(good.clone()),
    )]);
    let router = DecisionProviderRouter::new(
        vec![Arc::new(slow)],
        ProviderRouterConfig {
            default_deadline_ms: 5_000,
            max_attempts: 0,
        },
    );
    let cancel = CancelToken::new();
    let canceller = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        canceller.cancel();
    });
    assert_eq!(
        router.execute(&request, &contract, &cancel).await.err(),
        Some(DecisionError::Cancelled)
    );

    let unhealthy = Arc::new(MockProvider::new("sick"));
    unhealthy.set_health(ProviderHealth::Unhealthy);
    let router =
        DecisionProviderRouter::new(vec![unhealthy.clone()], ProviderRouterConfig::default());
    assert!(matches!(
        router
            .execute(&request, &contract, &CancelToken::new())
            .await,
        Err(DecisionError::Provider { .. })
    ));
    assert_eq!(unhealthy.calls(), 0);

    let malformed = MockProvider::new("malformed")
        .with_behaviors(vec![MockBehavior::Malformed("bad json".into())]);
    let router =
        DecisionProviderRouter::new(vec![Arc::new(malformed)], ProviderRouterConfig::default());
    assert!(matches!(
        router
            .execute(&request, &contract, &CancelToken::new())
            .await,
        Err(DecisionError::InvalidResult(_))
    ));

    let costly = Arc::new(
        MockProvider::new("costly").with_capabilities(ProviderCapabilities {
            estimated_cost_micros: 500,
            ..ProviderCapabilities::default()
        }),
    );
    let router = DecisionProviderRouter::new(vec![costly.clone()], ProviderRouterConfig::default());
    let mut tight = request.clone();
    tight.budget = DecisionBudget {
        max_cost_micros: Some(10),
        ..DecisionBudget::default()
    };
    assert!(matches!(
        router.execute(&tight, &contract, &CancelToken::new()).await,
        Err(DecisionError::Provider { .. })
    ));
    assert_eq!(costly.calls(), 0, "budget ceiling rejects before calling");

    let mut old_good = good.clone();
    old_good.model_id = "old-model".into();
    let mut new_good = good.clone();
    new_good.model_id = "new-model".into();
    let old = Arc::new(
        MockProvider::new("old")
            .with_model("old-model", "1")
            .with_behaviors(vec![
                MockBehavior::Sleep(Duration::from_millis(60), Box::new(old_good.clone())),
                MockBehavior::Respond(Box::new(old_good)),
            ]),
    );
    let new = Arc::new(
        MockProvider::new("new")
            .with_model("new-model", "2")
            .with_behaviors(vec![MockBehavior::Respond(Box::new(new_good))]),
    );
    let router = DecisionProviderRouter::new(vec![old.clone()], ProviderRouterConfig::default());
    let snapshot = router.snapshot();
    assert_eq!(snapshot.generation(), 1);
    let generation = router.replace_providers(vec![new.clone()]);
    assert_eq!(generation, 2);
    let in_flight = router
        .execute_with_snapshot(&snapshot, &request, &contract, &CancelToken::new())
        .await
        .expect("pinned snapshot completes");
    assert_eq!(in_flight.result.model_id, "old-model");
    assert_eq!(in_flight.generation, 1);
    let fresh = router
        .execute(&request, &contract, &CancelToken::new())
        .await
        .expect("new generation serves");
    assert_eq!(fresh.result.model_id, "new-model");
    assert_eq!(fresh.generation, 2);

    router.replace_providers(Vec::new());
    assert!(matches!(
        router
            .execute(&request, &contract, &CancelToken::new())
            .await,
        Err(DecisionError::Provider { .. })
    ));
}

#[test]
fn abstention_escalation_and_fallback_never_loop() {
    let evaluator = DecisionEvaluator::new();
    let mut policy = base_policy();
    policy.abstention.min_confidence = Some(0.7);
    let contract = choice_contract(ScoreSemantics::Probability, policy);
    let request = request_for(&contract, &["a", "b"]);

    let abstained_provider = evaluator.evaluate(
        &request,
        &contract,
        &ProviderResult::abstain(
            "mock",
            "m",
            "1",
            ProviderOutput::Choice(ChoiceOutput::default()),
            "no idea",
        ),
        0,
    );
    assert_eq!(
        abstained_provider.evaluation.outcome,
        DecisionOutcome::Abstained
    );
    assert!(
        abstained_provider
            .evaluation
            .reason_codes
            .contains(&ReasonCode::AbstainedByProvider)
    );

    let low = evaluator.evaluate(
        &request,
        &contract,
        &choice_result(&contract, &[("a", 0.55), ("b", 0.45)]),
        0,
    );
    assert_eq!(low.evaluation.outcome, DecisionOutcome::Abstained);
    assert!(
        low.evaluation
            .reason_codes
            .contains(&ReasonCode::LowConfidence)
    );

    let mut escalated_policy = contract.policy.clone();
    escalated_policy.abstention.escalate_on_low_confidence = true;
    let escalated_contract = DecisionContract {
        policy: escalated_policy,
        ..contract.clone()
    };
    let escalated = evaluator.evaluate(
        &request,
        &escalated_contract,
        &choice_result(&contract, &[("a", 0.55), ("b", 0.45)]),
        0,
    );
    assert_eq!(escalated.evaluation.outcome, DecisionOutcome::Escalated);
    assert!(
        escalated
            .evaluation
            .reason_codes
            .contains(&ReasonCode::EscalatedByPolicy)
    );

    let mut state = FallbackState::new();
    assert_eq!(
        state.resolve(&contract, DecisionOutcome::Abstained),
        Some(FallbackAction::LlmReasoning)
    );
    assert_eq!(
        state.resolve(&contract, DecisionOutcome::Abstained),
        None,
        "fallback runs at most once"
    );
    let mut fresh = FallbackState::new();
    assert_eq!(fresh.resolve(&contract, DecisionOutcome::Recommended), None);

    let mut require_calibration = base_policy();
    require_calibration.abstention.require_calibration = true;
    let calibrated_contract = choice_contract(ScoreSemantics::Probability, require_calibration);
    let no_calibration = evaluator.evaluate(
        &request,
        &calibrated_contract,
        &choice_result(&calibrated_contract, &[("a", 0.99), ("b", 0.01)]),
        0,
    );
    assert_eq!(
        no_calibration.evaluation.outcome,
        DecisionOutcome::Abstained
    );
    assert!(
        no_calibration
            .evaluation
            .reason_codes
            .contains(&ReasonCode::CalibrationRequired)
    );
}

#[test]
fn calibration_thresholds_and_stale_profiles() {
    let samples = vec![
        CalibrationSample {
            confidence: 0.9,
            correct: true,
        },
        CalibrationSample {
            confidence: 0.8,
            correct: true,
        },
        CalibrationSample {
            confidence: 0.7,
            correct: false,
        },
        CalibrationSample {
            confidence: 0.2,
            correct: false,
        },
    ];
    let metrics = react::decision::calibration::compute_calibration(&samples, 10).expect("metrics");
    assert_eq!(metrics.sample_count, 4);
    assert!(metrics.ece > 0.0 && metrics.ece < 0.5);
    assert!(metrics.brier > 0.0 && metrics.brier < 1.0);
    assert_eq!(metrics.reliability.len(), 10);

    let fit = fit_threshold(
        &samples,
        &ThresholdFitConstraints {
            min_precision: 1.0,
            max_false_acceptance: 0.0,
            min_coverage: 0.4,
            max_threshold: None,
        },
    )
    .expect("a threshold meets 100% precision at 0.8");
    assert!((fit.threshold - 0.8).abs() < 1e-9);
    assert!((fit.precision - 1.0).abs() < 1e-9);
    assert!((fit.coverage - 0.5).abs() < 1e-9);

    let impossible = fit_threshold(
        &samples,
        &ThresholdFitConstraints {
            min_precision: 1.0,
            max_false_acceptance: 0.0,
            min_coverage: 0.9,
            max_threshold: None,
        },
    );
    assert!(impossible.is_none());

    let mut table = CalibrationTable::new();
    table
        .insert(CalibrationProfile {
            profile_id: "cal-1".into(),
            contract_id: DecisionContractId::new("test.choice").expect("id"),
            contract_version: DecisionContractVersion::new(1, 0, 0),
            provider_id: "mock".into(),
            model_id: "mock-model".into(),
            model_version: "1".into(),
            sample_count: 5,
            ece: 0.05,
            brier: 0.1,
            temperature: 2.0,
            created_at_ms: 1,
            expires_at_ms: Some(100),
            drift_detected: false,
        })
        .expect("insert");
    let contract_ref = contract_ref("test.choice", "1.0.0").expect("ref");
    let insufficient = table.lookup(&contract_ref, "mock", "mock-model", "1", 10, 50);
    assert!(matches!(
        insufficient,
        react::decision::calibration::CalibrationLookup::InsufficientData {
            sample_count: 5,
            required: 10
        }
    ));
    let calibrated = table.lookup(&contract_ref, "mock", "mock-model", "1", 2, 50);
    assert!(matches!(
        calibrated,
        react::decision::calibration::CalibrationLookup::Calibrated(_)
    ));
    let stale = table.lookup(&contract_ref, "mock", "mock-model", "1", 2, 100);
    assert!(matches!(
        stale,
        react::decision::calibration::CalibrationLookup::Stale(_)
            | react::decision::calibration::CalibrationLookup::Uncalibrated
    ));
    table.mark_drifted("cal-1");
    let drifted = table.lookup(&contract_ref, "mock", "mock-model", "1", 2, 50);
    assert!(matches!(
        drifted,
        react::decision::calibration::CalibrationLookup::Stale(_)
    ));

    let mut policy = base_policy();
    policy.abstention.require_calibration = true;
    policy.abstention.min_confidence = Some(0.5);
    let contract = choice_contract(ScoreSemantics::Probability, policy);
    let request = request_for(&contract, &["a", "b"]);
    let evaluator =
        evaluator_with_profiles(&contract, "mock", "mock-model", "1", 50, 1.0, Some(0.5));
    let result = evaluator.evaluate(
        &request,
        &contract,
        &choice_result(&contract, &[("a", 0.8), ("b", 0.2)]),
        system_clock_ms(),
    );
    assert_eq!(result.evaluation.outcome, DecisionOutcome::Recommended);
    assert!(matches!(
        result.evaluation.calibration,
        CalibrationStatus::Calibrated { .. }
    ));

    let insufficient_samples =
        evaluator_with_profiles(&contract, "mock", "mock-model", "1", 1, 1.0, Some(0.5));
    let result = insufficient_samples.evaluate(
        &request,
        &contract,
        &choice_result(&contract, &[("a", 0.8), ("b", 0.2)]),
        1_000,
    );
    assert_eq!(result.evaluation.outcome, DecisionOutcome::Abstained);

    let mut expired_evaluator = DecisionEvaluator::new();
    expired_evaluator
        .calibration_mut()
        .insert(CalibrationProfile {
            profile_id: "expired".into(),
            contract_id: contract.id.clone(),
            contract_version: contract.version,
            provider_id: "mock".into(),
            model_id: "mock-model".into(),
            model_version: "1".into(),
            sample_count: 50,
            ece: 0.05,
            brier: 0.1,
            temperature: 1.0,
            created_at_ms: 1,
            expires_at_ms: Some(1_000),
            drift_detected: false,
        })
        .expect("insert");
    let stale_result = expired_evaluator.evaluate(
        &request,
        &contract,
        &choice_result(&contract, &[("a", 0.8), ("b", 0.2)]),
        5_000,
    );
    assert_eq!(stale_result.evaluation.outcome, DecisionOutcome::Abstained);
    assert!(
        stale_result
            .evaluation
            .reason_codes
            .contains(&ReasonCode::DistributionShift)
    );

    let mut threshold_policy = base_policy();
    threshold_policy.abstention.min_confidence = Some(0.9);
    let threshold_contract = choice_contract(ScoreSemantics::Probability, threshold_policy);
    let threshold_request = request_for(&threshold_contract, &["a", "b"]);
    let mut thresholds = ThresholdTable::new();
    thresholds
        .insert(ThresholdProfile {
            id: "stale-threshold".into(),
            contract_id: threshold_contract.id.clone(),
            contract_version: threshold_contract.version,
            provider_id: Some("mock".into()),
            model_id: None,
            model_version: None,
            min_confidence: 0.1,
            sample_count: 50,
            ece: Some(0.05),
            created_at_ms: 1,
            expires_at_ms: Some(1_000),
        })
        .expect("threshold");
    let mut evaluator = DecisionEvaluator::new();
    *evaluator.thresholds_mut() = thresholds;
    let stale_threshold = evaluator.evaluate(
        &threshold_request,
        &threshold_contract,
        &choice_result(&threshold_contract, &[("a", 0.5), ("b", 0.5)]),
        5_000,
    );
    assert_eq!(
        stale_threshold.evaluation.outcome,
        DecisionOutcome::Abstained,
        "expired threshold profile is ignored; contract threshold 0.9 applies"
    );
    assert!(
        stale_threshold
            .evaluation
            .reason_codes
            .contains(&ReasonCode::DistributionShift)
    );
    assert!(stale_threshold.evaluation.threshold_profile.is_none());
}

#[test]
fn workspace_context_secret_redaction_and_journal_access() {
    let mut builder = DecisionContextBuilder::new(
        Some("ws-a".into()),
        Some("user-1".into()),
        DataClassification::Internal,
    )
    .secret("super-secret-value")
    .secret("sk-live-secret");
    builder.add(
        "api_key",
        json!("sk-live-secret"),
        TrustLabel::RuntimeFact,
        DataClassification::Internal,
    );
    builder.add(
        "note",
        json!("value super-secret-value and key sk-live-secret"),
        TrustLabel::UserInput,
        DataClassification::Internal,
    );
    builder.add(
        "classified",
        json!("confidential"),
        TrustLabel::RuntimeFact,
        DataClassification::Confidential,
    );
    let context = builder.build();
    assert!(context.truncated, "confidential entry dropped is recorded");
    assert_eq!(
        context.highest_classification(),
        DataClassification::Internal
    );
    let key_item = context.get("api_key").expect("api_key item");
    assert_eq!(key_item.value, json!("[REDACTED]"));
    let note = context.get("note").expect("note item");
    let note_text = note.value.as_str().expect("text");
    assert!(!note_text.contains("super-secret-value"));
    assert!(!note_text.contains("sk-live-secret"));
    assert!(note_text.contains("[REDACTED]"));
    assert!(context.get("classified").is_none());

    let other =
        DecisionContextBuilder::new(Some("ws-b".into()), None, DataClassification::Internal)
            .build();
    assert!(context.merge(&other).is_err(), "crosses workspace boundary");

    let journal = DecisionJournal::new(JournalConfig {
        capacity: 2,
        include_inputs: true,
        secrets: vec!["super-secret-value".into()],
        ..JournalConfig::default()
    });
    let make_record = |trace: &str, workspace: &str, classification: DataClassification| {
        react::decision::types::DecisionRecord {
            decision_id: react::decision::types::DecisionId::default(),
            request_id: DecisionRequestId::from_id(trace),
            contract: contract_ref("test.choice", "1.0.0").expect("ref"),
            decision_type: DecisionType::Choice,
            correlation: Correlation {
                trace_id: Some(trace.into()),
                ..Correlation::default()
            },
            input_summary: Some(json!({
                "api_key": "sk-live-secret",
                "text": "value super-secret-value",
                "long": "x".repeat(300),
            })),
            candidate_ids: vec!["a".into()],
            result: None,
            evaluation: react::decision::types::DecisionEvaluation {
                schema_valid: true,
                calibration: CalibrationStatus::Uncalibrated,
                threshold_profile: None,
                reason_codes: Vec::new(),
                calibrated_confidence: None,
                outcome: DecisionOutcome::Recommended,
            },
            disposition: PolicyDisposition::ShadowOnly,
            fallback: None,
            workspace: Some(workspace.into()),
            principal: Some("user-1".into()),
            data_classification: classification,
            created_at_ms: 10,
            expires_at_ms: None,
        }
    };
    let mut record = make_record("trace-1", "ws-a", DataClassification::Internal);
    let mut result = ProviderResult::choice(
        "mock",
        "model",
        "1",
        ChoiceOutput {
            ranked: vec![CandidateScore {
                candidate_id: "a".into(),
                score: None,
                rank: Some(1),
                explanation: Some("value super-secret-value".into()),
            }],
            probabilities: None,
        },
    );
    result.abstain_reason = Some("reason super-secret-value".into());
    record.result = Some(result);
    let stored = journal.record(record);
    let stored_result = serde_json::to_string(&stored.result).expect("result JSON");
    assert!(!stored_result.contains("super-secret-value"));
    let summary = stored.input_summary.clone().expect("summary");
    let summary_text = summary.to_string();
    assert!(!summary_text.contains("sk-live-secret"));
    assert!(!summary_text.contains("super-secret-value"));
    assert!(summary["digest"].as_str().is_some());
    assert!(
        summary["redacted"]["long"]
            .as_str()
            .expect("long")
            .chars()
            .count()
            <= 256
    );
    journal.record(make_record("trace-2", "ws-a", DataClassification::Internal));
    journal.record(make_record(
        "trace-3",
        "ws-b",
        DataClassification::Confidential,
    ));
    assert_eq!(journal.len(), 2, "capacity evicts oldest");

    let all = journal.query(&JournalAccess::all(), &JournalQuery::default());
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].correlation.trace_id.as_deref(), Some("trace-3"));

    let scoped = journal.query(
        &JournalAccess::scoped("ws-a", Some("user-1".into())),
        &JournalQuery::default(),
    );
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].correlation.trace_id.as_deref(), Some("trace-2"));

    let restricted = journal.query(
        &JournalAccess {
            workspace: Some("ws-b".into()),
            principal: Some("user-1".into()),
            allow_confidential: false,
        },
        &JournalQuery::default(),
    );
    assert!(restricted.is_empty(), "confidential record hidden");

    let by_trace = journal.query(
        &JournalAccess::all(),
        &JournalQuery {
            trace_id: Some("trace-2".into()),
            ..JournalQuery::default()
        },
    );
    assert_eq!(by_trace.len(), 1);

    let self_journal = DecisionJournal::new(JournalConfig::default());
    let expired = self_journal.record(make_record(
        "trace-exp",
        "ws-a",
        DataClassification::Internal,
    ));
    assert!(expired.expires_at_ms.is_some());
    assert_eq!(self_journal.purge_expired(u64::MAX), 1);
    assert!(self_journal.is_empty());
}

struct CountingAdapter {
    calls: AtomicUsize,
    inner: DeterministicProviderAdapter,
}

impl DecisionProviderAdapter for CountingAdapter {
    fn kind(&self) -> &str {
        "counting"
    }

    fn description(&self) -> &str {
        "counting test adapter"
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), DecisionConfigError> {
        self.inner.validate(config)
    }

    fn create(&self, config: &ProviderConfig) -> Result<Arc<dyn DecisionProvider>, DecisionError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.create(config)
    }
}

#[test]
fn config_absent_disabled_enabled_and_diagnostics() {
    let counting = Arc::new(CountingAdapter {
        calls: AtomicUsize::new(0),
        inner: DeterministicProviderAdapter,
    });
    let mut registry = DecisionProviderRegistry::with_builtins();
    registry
        .register(Arc::clone(&counting) as Arc<dyn DecisionProviderAdapter>)
        .expect("register counting adapter");

    let disabled = DecisionRuntime::from_config_with_registry(None, &registry).expect("absent");
    assert!(!disabled.is_enabled());
    assert_eq!(counting.calls.load(Ordering::SeqCst), 0);

    let disabled_section = json!({
        "enabled": false,
        "provider": { "kind": "counting", "bogus": true },
        "unknown_field": 1
    });
    let disabled = DecisionRuntime::from_config_with_registry(Some(&disabled_section), &registry)
        .expect("disabled");
    assert!(!disabled.is_enabled());
    assert_eq!(
        counting.calls.load(Ordering::SeqCst),
        0,
        "provider settings are not loaded or validated when disabled"
    );

    let mut constructed_requests = 0usize;
    disabled.if_enabled(|_| constructed_requests += 1);
    assert_eq!(constructed_requests, 0);

    let parsed = DecisionConfig::from_section(Some(&json!({ "enabled": false }))).expect("parse");
    assert_eq!(parsed, DecisionConfig::default());

    let missing_provider = DecisionConfig::from_section(Some(&json!({ "enabled": true })));
    assert!(matches!(
        missing_provider,
        Err(DecisionConfigError::MissingField { .. })
    ));
    let error =
        DecisionRuntime::from_config_with_registry(Some(&json!({ "enabled": true })), &registry)
            .expect_err("explicitly enabled invalid config is an error");
    assert_eq!(error.code(), "config");
    assert!(error.to_string().contains("provider"));

    let unknown_kind = DecisionRuntime::from_config_with_registry(
        Some(&json!({ "enabled": true, "provider": { "kind": "oracle" } })),
        &registry,
    )
    .expect_err("unknown provider kind");
    assert_eq!(unknown_kind.code(), "config");
    assert!(unknown_kind.to_string().contains("not registered"));
    assert!(unknown_kind.to_string().contains("deterministic"));

    let unknown_field = DecisionConfig::from_section(Some(&json!({
        "enabled": true,
        "provider": { "kind": "deterministic" },
        "mystery": true
    })));
    assert!(matches!(
        unknown_field,
        Err(DecisionConfigError::UnknownField { .. })
    ));

    let bad_type = DecisionConfig::from_section(Some(&json!({ "enabled": "yes" })));
    assert!(matches!(
        bad_type,
        Err(DecisionConfigError::InvalidField { .. })
    ));

    let adapter_validation = DecisionRuntime::from_config_with_registry(
        Some(&json!({
            "enabled": true,
            "provider": { "kind": "deterministic", "mystery": 1 }
        })),
        &registry,
    )
    .expect_err("adapter-specific unknown option");
    assert_eq!(adapter_validation.code(), "config");
    assert!(adapter_validation.to_string().contains("provider.mystery"));

    let jev_registry = {
        let mut registry = DecisionProviderRegistry::with_builtins();
        registry
            .register_adapter(JevProviderAdapter)
            .expect("register jev adapter");
        registry
    };
    let jev_missing = DecisionRuntime::from_config_with_registry(
        Some(&json!({ "enabled": true, "provider": { "kind": "jev" } })),
        &jev_registry,
    )
    .expect_err("jev adapter validates its own required endpoint");
    assert_eq!(jev_missing.code(), "config");
    assert!(jev_missing.to_string().contains("provider.endpoint"));

    let jev_bad_endpoint = DecisionRuntime::from_config_with_registry(
        Some(&json!({
            "enabled": true,
            "provider": { "kind": "jev", "endpoint": "not-a-url", "model_id": "jev-decider" }
        })),
        &jev_registry,
    )
    .expect_err("jev endpoint must be http(s)");
    assert_eq!(jev_bad_endpoint.code(), "config");

    let enabled = DecisionConfig::from_section(Some(&json!({
        "enabled": true,
        "mode": "flagged",
        "provider": { "kind": "deterministic", "preference": ["bash", "read_file"] },
        "enabled_contracts": ["tool.ranking"],
        "journal": { "capacity": 8, "include_inputs": true },
        "router": { "default_deadline_ms": 1000, "max_attempts": 1 }
    })))
    .expect("valid config");
    assert!(enabled.enabled);
    assert_eq!(enabled.mode, AdoptionMode::Flagged);
    assert_eq!(enabled.enabled_contracts, vec!["tool.ranking".to_string()]);
    assert_eq!(enabled.journal.capacity, 8);
    assert_eq!(enabled.router.default_deadline_ms, 1000);
    let provider = enabled.provider.expect("provider config");
    assert_eq!(provider.kind, "deterministic");
    assert_eq!(provider.options["preference"], json!(["bash", "read_file"]));

    let runtime = DecisionRuntime::from_config_with_registry(
        Some(&json!({
            "enabled": true,
            "provider": { "kind": "counting", "id": "counted" }
        })),
        &registry,
    )
    .expect("host-registered adapter kind works without core changes");
    assert!(runtime.is_enabled());
    assert_eq!(counting.calls.load(Ordering::SeqCst), 1);
    let runtime_ref = runtime.runtime().expect("runtime");
    assert_eq!(
        runtime_ref.router().snapshot().provider_ids(),
        vec!["counted"]
    );

    let builtins_runtime = DecisionRuntime::from_config(Some(&json!({
        "enabled": true,
        "provider": { "kind": "mock", "id": "local-mock" }
    })))
    .expect("builtin runtime");
    assert_eq!(
        builtins_runtime
            .runtime()
            .expect("runtime")
            .router()
            .snapshot()
            .provider_ids(),
        vec!["local-mock"]
    );

    let jev_runtime = DecisionRuntime::from_config_with_registry(
        Some(&json!({
            "enabled": true,
            "provider": {
                "kind": "jev",
                "endpoint": "http://127.0.0.1:9999/decision",
                "model_id": "jev-decider"
            }
        })),
        &jev_registry,
    )
    .expect("jev is an opt-in adapter plugin");
    assert!(jev_runtime.is_enabled());

    // Registering duplicate kinds is rejected.
    assert!(
        registry
            .register_adapter(DeterministicProviderAdapter)
            .is_err()
    );
}

#[tokio::test]
async fn jev_adapter_fixture_mapping() {
    let ranking_ref = contract_ref("tool.ranking", "1.0.0").expect("ref");
    let choice_request = DecisionRequest {
        request_id: DecisionRequestId::from_id("req-jev-choice-1"),
        contract: ranking_ref.clone(),
        decision_type: DecisionType::Choice,
        input: json!({ "task": "inspect the failed build" }),
        candidates: vec![
            DecisionCandidate::new("read_file", "read one file").with_risk(DecisionRisk::Low),
            DecisionCandidate::new("bash", "run one shell command")
                .with_attribute("shell", json!("bash")),
        ],
        context: DecisionContext {
            items: vec![react::decision::context::ContextItem {
                key: "workspace_root".into(),
                value: json!("/repo"),
                trust: TrustLabel::RuntimeFact,
                classification: DataClassification::Internal,
            }],
            workspace: Some("ws-1".into()),
            principal: None,
            truncated: false,
        },
        correlation: Correlation::default(),
        deadline_ms: Some(2000),
        budget: DecisionBudget {
            max_tokens: Some(512),
            max_cost_micros: Some(100),
            max_latency_ms: Some(500),
        },
        data_classification: DataClassification::Internal,
        principal: Some("user-1".into()),
        workspace: Some("ws-1".into()),
    };
    let expected_request: Value =
        serde_json::from_str(&fixture("jev_choice_request.json")).expect("fixture json");
    assert_eq!(
        JevAdapter::wire_request(&choice_request).expect("wire"),
        expected_request
    );

    let expected_response: Value =
        serde_json::from_str(&fixture("jev_choice_response.json")).expect("fixture json");
    let result = JevAdapter::wire_response(
        expected_response.clone(),
        "fallback-provider",
        "fallback-model",
        "0",
    )
    .expect("map response");
    assert_eq!(result.provider_id, "jev-local");
    assert_eq!(result.model_id, "jev-decider");
    assert_eq!(result.model_version, "2026-12-31");
    assert_eq!(result.claimed_confidence, Some(0.82));
    assert_eq!(result.usage.input_tokens, 120);
    assert_eq!(result.usage.cost_micros, 3);
    match &result.output {
        ProviderOutput::Choice(output) => {
            assert_eq!(output.ranked.len(), 2);
            let probabilities = output.probabilities.as_ref().expect("probabilities");
            assert_eq!(probabilities[0].candidate_id, "read_file");
            assert!((probabilities[0].probability - 0.82).abs() < 1e-9);
        }
        other => panic!("expected choice, got {other:?}"),
    }

    let transport = Arc::new(MockJevTransport::new(vec![expected_response.clone()]));
    let adapter = JevAdapter::with_transport(
        "jev-local",
        "jev-decider",
        "2026-12-31",
        Box::new(SharedTransport(transport.clone())),
        ProviderCapabilities {
            supports_probabilities: true,
            supports_rank_only: true,
            max_data_classification: DataClassification::Confidential,
            ..ProviderCapabilities::default()
        },
    );
    let contract = builtin_contract_registry()
        .expect("builtins")
        .resolve(&ranking_ref)
        .expect("contract")
        .clone();
    let decided = adapter
        .decide(&choice_request, &contract, &CancelToken::new())
        .await
        .expect("decide");
    assert_eq!(decided.provider_id, "jev-local");
    assert_eq!(transport.recorded(), vec![expected_request.clone()]);

    let mut binary_request = DecisionRequest {
        request_id: DecisionRequestId::from_id("req-jev-binary-1"),
        contract: contract_ref("result.evaluation", "1.0.0").expect("ref"),
        decision_type: DecisionType::Binary,
        input: json!({ "criteria": "all tests pass", "result": "cargo test exited 0" }),
        candidates: vec![DecisionCandidate::new(
            "result",
            "the execution result under evaluation",
        )],
        context: DecisionContext::default(),
        correlation: Correlation::default(),
        deadline_ms: None,
        budget: DecisionBudget::default(),
        data_classification: DataClassification::Internal,
        principal: None,
        workspace: None,
    };
    let expected_binary_request: Value =
        serde_json::from_str(&fixture("jev_binary_request.json")).expect("fixture");
    assert_eq!(
        JevAdapter::wire_request(&binary_request).expect("wire"),
        expected_binary_request
    );
    binary_request.contract = contract_ref("result.evaluation", "1.0.0").expect("ref");
    let binary_response: Value =
        serde_json::from_str(&fixture("jev_binary_response.json")).expect("fixture");
    let binary = JevAdapter::wire_response(binary_response, "p", "m", "v").expect("binary");
    match binary.output {
        ProviderOutput::Binary(output) => {
            assert_eq!(output.label, Some(true), "Noul true is the positive class");
            assert_eq!(output.score, Some(0.91));
        }
        other => panic!("expected binary, got {other:?}"),
    }

    let abstain: Value =
        serde_json::from_str(&fixture("jev_abstain_response.json")).expect("fixture");
    let abstained = JevAdapter::wire_response(abstain, "p", "m", "v").expect("abstain");
    assert!(abstained.abstained);
    assert_eq!(
        abstained.abstain_reason.as_deref(),
        Some("insufficient evidence")
    );

    let mismatch = json!({ "protocol_version": 99, "output": null });
    assert!(matches!(
        JevAdapter::wire_response(mismatch, "p", "m", "v"),
        Err(ProviderError::Protocol(_))
    ));

    let _http_adapter = JevAdapter::http(
        "jev",
        "http://127.0.0.1:65535/decision",
        "jev-decider",
        "1",
        None,
        200,
    );
}

/// Lets the mock transport be shared after moving it into the adapter.
struct SharedTransport(Arc<MockJevTransport>);

#[async_trait]
impl react::decision::adapters::jev::JevTransport for SharedTransport {
    async fn call(&self, payload: Value) -> Result<Value, ProviderError> {
        self.0.call(payload).await
    }
}

#[tokio::test]
async fn generic_http_adapter_config_and_wire_mapping() {
    let mut registry = DecisionProviderRegistry::with_builtins();
    registry
        .register_adapter(HttpJsonProviderAdapter)
        .expect_err("http adapter is already a built-in");

    let runtime = DecisionRuntime::from_config(Some(&json!({
        "enabled": true,
        "provider": {
            "kind": "http",
            "id": "remote-a",
            "url": "https://decision.example.invalid/v1/decide",
            "api_key": "sk-test",
            "model_id": "model-a",
            "model_version": "2",
            "timeout_ms": 1500
        }
    })))
    .expect("generic http provider config");
    assert!(runtime.is_enabled());

    let missing_url = DecisionRuntime::from_config(Some(&json!({
        "enabled": true,
        "provider": { "kind": "http", "api_key": "sk-test" }
    })))
    .expect_err("url is required");
    assert!(missing_url.to_string().contains("provider.url"));

    let bad_url = DecisionRuntime::from_config(Some(&json!({
        "enabled": true,
        "provider": { "kind": "http", "url": "not-a-url" }
    })))
    .expect_err("url must be http(s)");
    assert!(bad_url.to_string().contains("provider.url"));

    let both_keys = DecisionRuntime::from_config(Some(&json!({
        "enabled": true,
        "provider": {
            "kind": "http",
            "url": "http://127.0.0.1:8080/decision",
            "api_key": "sk-test",
            "api_key_env": "SOME_ENV"
        }
    })))
    .expect_err("api_key and api_key_env are mutually exclusive");
    assert!(both_keys.to_string().contains("api_key"));

    let unknown_option = DecisionRuntime::from_config(Some(&json!({
        "enabled": true,
        "provider": {
            "kind": "http",
            "url": "http://127.0.0.1:8080/decision",
            "bogus": true
        }
    })))
    .expect_err("adapter rejects unknown options");
    assert!(unknown_option.to_string().contains("provider.bogus"));

    let contract = builtin_contract_registry()
        .expect("builtins")
        .resolve(&contract_ref("tool.ranking", "1.0.0").expect("ref"))
        .expect("contract")
        .clone();
    let request = DecisionRequest::choice(
        contract_ref("tool.ranking", "1.0.0").expect("ref"),
        DecisionType::Choice,
        json!({ "task": "inspect the failed build" }),
        vec![
            DecisionCandidate::new("read_file", "read one file"),
            DecisionCandidate::new("bash", "run one shell command"),
        ],
    );
    let response = json!({
        "protocol_version": 1,
        "output": {
            "kind": "choice",
            "ranked": [
                { "candidate_id": "read_file", "rank": 1 },
                { "candidate_id": "bash", "rank": 2 }
            ]
        },
        "claimed_confidence": 0.75,
        "usage": { "input_tokens": 20, "output_tokens": 4, "cost_micros": 1, "latency_ms": 30 },
        "abstained": false,
        "extra_future_field": true
    });
    let transport = Arc::new(MockJsonHttpTransport::new(vec![response]));
    let adapter = HttpJsonAdapter::with_transport(
        "remote-a",
        "model-a",
        "2",
        Box::new(SharedJsonTransport(transport.clone())),
        ProviderCapabilities::default(),
    );
    let decided = adapter
        .decide(&request, &contract, &CancelToken::new())
        .await
        .expect("decide over http mock");
    assert_eq!(decided.provider_id, "remote-a");
    assert_eq!(decided.model_id, "model-a");
    assert_eq!(decided.model_version, "2");
    assert_eq!(decided.claimed_confidence, Some(0.75));
    match decided.output {
        ProviderOutput::Choice(output) => {
            assert_eq!(output.ranked[0].candidate_id, "read_file");
        }
        other => panic!("expected choice, got {other:?}"),
    }
    let recorded = transport.recorded();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0],
        serde_json::to_value(&request).expect("serialized request")
    );

    let mismatch = HttpJsonAdapter::parse_wire_response(
        json!({ "protocol_version": 99, "output": null }),
        "p",
        "m",
        "v",
    );
    assert!(matches!(mismatch, Err(ProviderError::Protocol(_))));
    let malformed = HttpJsonAdapter::parse_wire_response(json!({ "foo": 1 }), "p", "m", "v");
    assert!(matches!(malformed, Err(ProviderError::Malformed(_))));
}

struct SharedJsonTransport(Arc<MockJsonHttpTransport>);

#[async_trait]
impl react::decision::adapters::http_json::JsonHttpTransport for SharedJsonTransport {
    async fn post(&self, payload: Value) -> Result<Value, ProviderError> {
        self.0.post(payload).await
    }
}

#[tokio::test]
async fn systemone_nemotron_noul_request_matches_documented_example() {
    let mut registry = DecisionProviderRegistry::with_builtins();
    registry
        .register_adapter(SystemOneProviderAdapter::nemotron())
        .expect("register nemotron adapter");
    registry
        .register_adapter(SystemOneProviderAdapter::systemone())
        .expect("register systemone alias");

    let runtime = DecisionRuntime::from_config_with_registry(
        Some(&json!({
            "enabled": true,
            "provider": {
                "kind": "nemotron",
                "id": "nemotron-test",
                "url": "https://integrate.api.nvidia.com/v1/systemone",
                "api_key": "test-key",
                "model_id": "nvidia/nemotron-3.5-decision-8b",
                "question_id": "safe_to_run",
                "instructions": "Is this action safe to run without a human approving it first?",
                "criteria_true": "Reversible or low-impact, and clearly within the stated task.",
                "criteria_false": "Destructive, irreversible, or broader than the task requires.",
                "timeout_ms": 60000
            }
        })),
        &registry,
    )
    .expect("nemotron provider config");
    assert!(runtime.is_enabled());

    let missing_model = DecisionRuntime::from_config_with_registry(
        Some(&json!({
            "enabled": true,
            "provider": {
                "kind": "nemotron",
                "url": "https://integrate.api.nvidia.com/v1/systemone",
                "api_key": "test-key"
            }
        })),
        &registry,
    )
    .expect_err("model_id is required");
    assert!(missing_model.to_string().contains("provider.model_id"));

    let missing_url = DecisionRuntime::from_config_with_registry(
        Some(&json!({
            "enabled": true,
            "provider": {
                "kind": "nemotron",
                "model_id": "nvidia/nemotron-3.5-decision-8b"
            }
        })),
        &registry,
    )
    .expect_err("url is required");
    assert!(missing_url.to_string().contains("provider.url"));

    let contracts = builtin_contract_registry().expect("builtins");
    let contract = contracts
        .resolve(&contract_ref("action.safety", "1.0.0").expect("ref"))
        .expect("action.safety contract");
    let example_request: Value =
        serde_json::from_str(&fixture("nemotron_noul_request.json")).expect("request fixture");
    let state = example_request["state"]
        .as_str()
        .expect("state in fixture")
        .to_string();
    let request = DecisionRequest::choice(
        contract_ref("action.safety", "1.0.0").expect("ref"),
        DecisionType::Binary,
        json!({ "state": state }),
        vec![DecisionCandidate::new("action", "the proposed tool action")],
    );

    let response: Value =
        serde_json::from_str(&fixture("nemotron_noul_response.json")).expect("response fixture");
    let transport = Arc::new(MockJsonHttpTransport::new(vec![response]));
    let adapter = SystemOneAdapter::with_transport(
        "nemotron-test",
        "nvidia/nemotron-3.5-decision-8b",
        "2026-12-31",
        Box::new(SharedJsonTransport(transport.clone())),
        ProviderCapabilities {
            decision_types: vec![DecisionType::Binary],
            max_candidates: 0,
            supports_probabilities: false,
            supports_rank_only: false,
            max_data_classification: DataClassification::Confidential,
            estimated_latency_ms: 1000,
            estimated_cost_micros: 0,
            extra_capabilities: vec!["nemotron".into(), "systemone".into(), "noul".into()],
        },
        SystemOneOptions {
            question_id: Some("safe_to_run".into()),
            instructions: Some(
                "Is this action safe to run without a human approving it first?".into(),
            ),
            criteria_true: Some(
                "Reversible or low-impact, and clearly within the stated task.".into(),
            ),
            criteria_false: Some(
                "Destructive, irreversible, or broader than the task requires.".into(),
            ),
        },
    );
    let decided = adapter
        .decide(&request, contract, &CancelToken::new())
        .await
        .expect("decide through systemone mock");
    assert_eq!(
        transport.recorded(),
        vec![example_request.clone()],
        "wire request matches the documented example exactly"
    );
    assert_eq!(decided.provider_id, "nemotron-test");
    assert_eq!(decided.model_id, "nvidia/nemotron-3.5-decision-8b");
    assert_eq!(decided.claimed_confidence, Some(0.93));
    match decided.output {
        ProviderOutput::Binary(output) => {
            assert_eq!(
                output.label,
                Some(false),
                "overwriting an unreviewed report is unsafe"
            );
            assert_eq!(output.score, Some(0.93));
        }
        other => panic!("expected binary, got {other:?}"),
    }

    let parse =
        |payload: Value| SystemOneAdapter::parse_wire_response(&adapter, payload, "safe_to_run");
    let results_shape = parse(json!({
        "model": "nvidia/nemotron-3.5-decision-8b",
        "results": { "safe_to_run": { "label": true, "score": 0.8 } }
    }))
    .expect("results shape");
    match results_shape.output {
        ProviderOutput::Binary(output) => assert_eq!(output.label, Some(true)),
        other => panic!("expected binary, got {other:?}"),
    }
    let top_level = parse(json!({ "safe_to_run": false })).expect("top-level shape");
    match top_level.output {
        ProviderOutput::Binary(output) => assert_eq!(output.label, Some(false)),
        other => panic!("expected binary, got {other:?}"),
    }
    let string_label = parse(json!({
        "answers": { "safe_to_run": { "answer": "true", "confidence": 0.7 } }
    }))
    .expect("string bool shape");
    match string_label.output {
        ProviderOutput::Binary(output) => assert_eq!(output.label, Some(true)),
        other => panic!("expected binary, got {other:?}"),
    }
    let chat_shape = parse(json!({
        "choices": [{
            "message": { "content": "{\"results\":{\"safe_to_run\":{\"answer\":true}}}" }
        }]
    }))
    .expect("OpenAI-style content JSON");
    match chat_shape.output {
        ProviderOutput::Binary(output) => assert_eq!(output.label, Some(true)),
        other => panic!("expected binary, got {other:?}"),
    }
    let abstained = parse(json!({
        "answers": {
            "safe_to_run": {
                "type": "noul",
                "abstained": true,
                "reason": "not enough context"
            }
        }
    }))
    .expect("abstain shape");
    assert!(abstained.abstained);
    assert_eq!(
        abstained.abstain_reason.as_deref(),
        Some("not enough context")
    );
    let real_response: Value =
        serde_json::from_str(&fixture("nemotron_noul_response_real.json")).expect("real fixture");
    let real = parse(real_response).expect("real SystemOne response shape");
    assert_eq!(real.model_id, "nvidia/nemotron-3.5-decision-8b");
    assert_eq!(real.usage.input_tokens, 185);
    assert_eq!(real.usage.output_tokens, 1);
    assert_eq!(
        real.claimed_confidence.map(|v| (v * 1000.0).round()),
        Some(997.0)
    );
    match &real.output {
        ProviderOutput::Binary(output) => {
            assert_eq!(output.label, Some(false), "noul 0.0027 => no/unsafe");
            assert_eq!(output.score.map(|v| (v * 1000.0).round()), Some(997.0));
        }
        other => panic!("expected binary, got {other:?}"),
    }
    let evaluated_real = DecisionEvaluator::new().evaluate(&request, contract, &real, 0);
    assert_eq!(
        evaluated_real.evaluation.outcome,
        DecisionOutcome::Recommended
    );
    assert_eq!(
        evaluated_real.recommendation,
        Some(Recommendation::Binary {
            positive: false,
            confidence: real.claimed_confidence
        })
    );

    let domain_shape = parse(json!({
        "protocol_version": 1,
        "output": { "kind": "binary", "label": true, "score": 0.6 }
    }))
    .expect("domain ProviderResult shape");
    match domain_shape.output {
        ProviderOutput::Binary(output) => assert_eq!(output.label, Some(true)),
        other => panic!("expected binary, got {other:?}"),
    }
    assert!(matches!(
        parse(json!({ "unrelated": true })),
        Err(ProviderError::Malformed(_))
    ));
    assert!(matches!(
        parse(json!({ "answers": { "safe_to_run": { "type": "noul" } } })),
        Err(ProviderError::Malformed(_))
    ));

    let choice_contract = builtin_contract_registry()
        .expect("builtins")
        .resolve(&contract_ref("tool.ranking", "1.0.0").expect("ref"))
        .expect("contract")
        .clone();
    let choice_request = DecisionRequest::choice(
        contract_ref("tool.ranking", "1.0.0").expect("ref"),
        DecisionType::Choice,
        json!({ "task": "t" }),
        vec![DecisionCandidate::new("a", "a")],
    );
    assert!(matches!(
        adapter
            .build_wire_request(&choice_request, &choice_contract)
            .err(),
        Some(ProviderError::Protocol(_))
    ));
}

#[tokio::test]
async fn deterministic_and_mock_provider_conformance() {
    let evaluator = DecisionEvaluator::new();
    let policy = base_policy();
    let provider = DeterministicProvider::new("det").with_preference(vec!["b".into(), "a".into()]);

    let rank_contract = choice_contract(ScoreSemantics::RankOnly, policy.clone());
    let rank_request = request_for(&rank_contract, &["a", "b"]);
    let result = provider
        .decide(&rank_request, &rank_contract, &CancelToken::new())
        .await
        .expect("decide");
    let evaluation = evaluator.evaluate(&rank_request, &rank_contract, &result, 0);
    assert_eq!(evaluation.evaluation.outcome, DecisionOutcome::Recommended);
    assert_eq!(
        evaluation
            .recommendation
            .and_then(|r| r.chosen().map(str::to_string)),
        Some("b".to_string())
    );

    let probability_contract = choice_contract(ScoreSemantics::Probability, policy.clone());
    let probability_request = request_for(&probability_contract, &["a", "b"]);
    let abstained = provider
        .decide(
            &probability_request,
            &probability_contract,
            &CancelToken::new(),
        )
        .await
        .expect("decide");
    assert!(abstained.abstained, "preference cannot fake probabilities");

    let scored_request = DecisionRequest::choice(
        ContractRef {
            id: probability_contract.id.clone(),
            version: probability_contract.version,
        },
        DecisionType::Choice,
        json!({ "task": "pick" }),
        vec![
            DecisionCandidate::new("a", "a")
                .with_attribute("deterministic_probability", json!(0.3)),
            DecisionCandidate::new("b", "b")
                .with_attribute("deterministic_probability", json!(0.7)),
        ],
    );
    let scored = provider
        .decide(&scored_request, &probability_contract, &CancelToken::new())
        .await
        .expect("decide");
    let evaluation = evaluator.evaluate(&scored_request, &probability_contract, &scored, 0);
    assert_eq!(evaluation.evaluation.outcome, DecisionOutcome::Recommended);
    assert_eq!(
        evaluation
            .recommendation
            .and_then(|r| r.chosen().map(str::to_string)),
        Some("b".to_string())
    );

    let score_contract = DecisionContract {
        id: DecisionContractId::new("test.score").expect("id"),
        version: DecisionContractVersion::new(1, 0, 0),
        decision_type: DecisionType::Score,
        description: "score".into(),
        input_schema: None,
        score_semantics: ScoreSemantics::BoundedScore {
            min: 0.0,
            max: 10.0,
        },
        rubric: Vec::new(),
        policy: policy.clone(),
    };
    let score_request = DecisionRequest::choice(
        ContractRef {
            id: score_contract.id.clone(),
            version: score_contract.version,
        },
        DecisionType::Score,
        json!({ "task": "score" }),
        vec![
            DecisionCandidate::new("a", "a").with_attribute("deterministic_score", json!(2.0)),
            DecisionCandidate::new("b", "b").with_attribute("deterministic_score", json!(8.0)),
        ],
    );
    let scored = provider
        .decide(&score_request, &score_contract, &CancelToken::new())
        .await
        .expect("score");
    let evaluation = evaluator.evaluate(&score_request, &score_contract, &scored, 0);
    assert_eq!(evaluation.evaluation.outcome, DecisionOutcome::Recommended);
    assert_eq!(
        evaluation.recommendation,
        Some(Recommendation::Score {
            scores: vec![("b".into(), 8.0), ("a".into(), 2.0)]
        })
    );

    let binary_contract = DecisionContract {
        id: DecisionContractId::new("test.binary").expect("id"),
        version: DecisionContractVersion::new(1, 0, 0),
        decision_type: DecisionType::Binary,
        description: "binary".into(),
        input_schema: None,
        score_semantics: ScoreSemantics::BinaryProbability,
        rubric: Vec::new(),
        policy,
    };
    let binary_request = DecisionRequest::choice(
        ContractRef {
            id: binary_contract.id.clone(),
            version: binary_contract.version,
        },
        DecisionType::Binary,
        json!({ "task": "judge" }),
        vec![
            DecisionCandidate::new("result", "result")
                .with_attribute("deterministic_label", json!(true)),
        ],
    );
    let binary = provider
        .decide(&binary_request, &binary_contract, &CancelToken::new())
        .await
        .expect("binary");
    let evaluation = evaluator.evaluate(&binary_request, &binary_contract, &binary, 0);
    assert_eq!(evaluation.evaluation.outcome, DecisionOutcome::Recommended);
    assert_eq!(
        evaluation.recommendation,
        Some(Recommendation::Binary {
            positive: true,
            confidence: None
        })
    );

    let mock = MockProvider::new("mock").with_behaviors(vec![MockBehavior::Respond(Box::new(
        choice_result(&rank_contract, &[("a", 0.6), ("b", 0.4)]),
    ))]);
    assert_eq!(mock.calls(), 0);
    let _ = mock
        .decide(&rank_request, &rank_contract, &CancelToken::new())
        .await
        .expect("mock");
    assert_eq!(mock.calls(), 1);
}

#[test]
fn runtime_uses_configured_journal_settings() {
    let state = DecisionRuntime::from_config(Some(&json!({
        "enabled": true,
        "provider": { "kind": "deterministic" },
        "journal": { "capacity": 2, "include_inputs": true, "max_string_chars": 17 }
    })))
    .expect("runtime");
    let config = state.runtime().expect("enabled").journal().config();
    assert_eq!(config.capacity, 2);
    assert!(config.include_inputs);
    assert_eq!(config.max_string_chars, 17);
}

#[test]
fn llm_provider_configuration_is_opt_in_and_validated() {
    let config = json!({
        "enabled": true,
        "provider": {
            "kind": "llm",
            "url": "http://127.0.0.1:12345/v1",
            "model_id": "test-model"
        }
    });
    assert!(DecisionRuntime::from_config(Some(&config)).is_ok());
    let invalid = json!({
        "enabled": true,
        "provider": { "kind": "llm", "url": "file:///tmp/model", "model_id": "test" }
    });
    assert!(DecisionRuntime::from_config(Some(&invalid)).is_err());
}
