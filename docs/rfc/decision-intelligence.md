# RFC: Decision Intelligence Runtime

Status: **implemented core** (`crates/react/src/decision`), proposed items
listed in §9. Related: #538, #537 (Ferris capability providers),
`ARCHITECTURE.md` (Runtime First, AI-Native not AI-authoritative).

## 1. Problem

BSH separates LLM-authored composition (`agent::composition`) from
deterministic approval (`capability::proposal::approve`) and workspace
execution. Finite decision work (ranking filtered tools/models, composition
suitability, semantic result checks, delegation target choice, loop progress)
still consumes open-ended LLM reasoning with no reusable contract, provider
abstraction, calibrated confidence, abstention policy, journal or benchmark.

## 2. Principles

1. AI recommends; Runtime decides and enforces.
2. One decision domain, not a new Agent; implemented at the `react` runtime
   level (`react::decision`) so every host layer can inject it as
   `Option<Arc<dyn DecisionEngine>>`.
3. Reuse authoritative components; no second Capability/Composition/Policy
   registry or execution path.
4. Deterministic code owns facts, schema, permissions, budgets, risk ceilings,
   hard constraints; decision models own bounded semantic ranking/classification.
5. Candidate space is explicit and runtime-supplied.
6. Abstention is a normal outcome.
7. Scores/probabilities are not truth; thresholds are fitted per task, provider,
   model and version from labelled data.
8. Traceable, redacted, bounded journal.
9. Progressive rollout: shadow → benchmark → flagged low-risk adoption.
10. Providers are replaceable; the framework is not tied to Jev or any model.

## 3. Architecture

```
Agent / ReAct / Composition planner
        │ explicit DecisionContract call site
        ▼
DecisionRuntime (react::decision)
  contract registry (versioned, lifecycle)
  request/context/candidate validation
  provider adapter registry → providers (local rules, model A, model B, Jev plugin…)
  route by type/capability/health/classification/budget/deadline
        │ ProviderResult
        ▼
DecisionEvaluator
  protocol/schema/candidate binding validation
  calibration lookup + threshold profile (partitioned, freshness checked)
  abstention/escalation policy, single-use fallback
        │ DecisionEvaluation + optional Recommendation
        ▼
Existing policy / approval / dispatch (authoritative)
        │
DecisionJournal (redacted/bounded) + events (metadata only)
        │
Offline benchmark / calibration
```

### Extension model (no Jev binding)

- `DecisionProvider` is the protocol-neutral provider trait.
- `DecisionProviderAdapter` validates adapter-owned config options and builds a
  provider for a config `kind`.
- `DecisionProviderRegistry` holds adapters. Core registers only
  `deterministic` and `mock`; hosts/extension layers register additional
  adapters (remote model services, local model runtimes, Jev, etc.).
- `DecisionRuntime::from_config_with_registry(section, &registry)` and
  `agent::agent::config::decision_runtime_from_value_with_registry` expose the
  registry to deployments.
- Jev is one optional adapter (`adapters::jev::JevProviderAdapter`, wire
  protocol `jev-decision-v1`), verified by fixtures; mapping must be confirmed
  against Jev's authoritative protocol before production. Jev types never leak
  into the domain. The Agent host ships it as a selectable plugin kind in
  `default_decision_registry()`; the `react` core registry (`with_builtins()`)
  does not bundle it.

### Sequence: explicit decision call with LLM fallback

```
caller → runtime.decide(request, mode)
runtime → contract registry: resolve exact version (reject unknown/retired)
runtime → validate input schema, candidates, classification
runtime → router.execute: filter healthy capable providers by classification,
          allowlist, budget, deadline; pin provider snapshot (generation)
provider → result | timeout | error | abstain
runtime → evaluator: schema/candidate binding, calibration, thresholds,
          abstention/escalation, fallback state (single use)
runtime → journal.record(redacted) + events
runtime → DecisionRun(outcome, recommendation?, fallback?, disposition)
caller: if not adopted and fallback == LlmReasoning → run original LLM path
        (hook not re-entered, at most once); LLM errors propagate unchanged.
```

### Sequence: ReAct engine hooks

- Turn start: if hooks installed and contract enabled, rank admitted tools once;
  shadow records only; flagged adoption requires all candidates low risk and
  only reorders existing names.
- Before LLM call: model routing hook; hard constraints filtered by code;
  built-in contract is shadow-only; only `AutoAdopted` changes `request.model`.
- No hooks installed: no request built, prompt/tool bytes unchanged (tested).

### Composition / capability boundary

`agent::composition` continues to parse model proposals; `capability::proposal::
approve` produces the only `ApprovedComposition` token and `resolve_approved`
builds the plan. Decision suitability scores are advisory input; they cannot
add capabilities, widen remote policy, lower risk ceilings or bypass approval
(tested).

## 4. Threat model

| Threat | Mitigation |
|---|---|
| Model invents a candidate/capability | Candidate ids validated against runtime-supplied unique set; unknown/duplicate/missing results invalid; engine has no execution API. |
| Model output parsed as authority | Output is data; policy/approval/dispatch remain authoritative; composition approval test. |
| Prompt/context exfiltration across workspace/principal | Context builder enforces classification ceiling and boundary merge; request classification checked against contract ceiling and provider capability; journal access scoped. |
| Secret leakage into journal/events | Secret-key/registered-secret redaction, string truncation, optional digest-only input, metadata-only events. |
| Provider hangs/loops | Deadline + timeout + cancellation token; router bounded attempts; fallback state single-use; LLM path bypasses hook. |
| Decision failure breaks LLM | Independent types/errors/lifecycle; decision errors encoded in outcome; LLM error propagates unchanged. |
| Stale/overconfident probabilities | Calibration profiles partitioned by contract/provider/model/version with minimum sample count, expiry and drift; stale profiles ignored; fallback to uncalibrated/abstention; thresholds fitted offline. |
| Rank-only output disguised as probability | Score semantics separated: Probability requires explicit distribution summing to ~1; RankOnly rejects probability payloads; Score never normalized into probability. |
| Binary ambiguity | Binary maps to Noul: `true` positive; `false` negative; explicit abstain is not negative. |
| Side-effecting auto adoption | Contract must allow it; low-risk classifier gate for tools; model routing builtin disallows adoption; flagged mode opt-in. |
| Retired/stale contract | Exact-version registry; retired rejected; `enabled_contracts` restricts call sites. |

## 5. Configuration and failure semantics decision

- Configuration lives in the **BSH global settings file**
  (`~/.bos/bsh/settings.toml`) under `[decision]`, editable from the BSH UI
  **Settings > Decision** pane; it is not read from the BOS home config
  (`~/.bos/conf/config.toml`). The provider API key is stored in the vault
  entry named by `api_key_vault` (written from the UI key field); an inline
  `api_key` is accepted on read for manual files and never written back, and
  `api_key_env` resolves from the environment when no vault/inline key exists.
- `[decision]` absent ≡ `enabled = false`. Provider options are not read,
  validated or instantiated; no discovery/health/network side effects. No
  Noop provider substitutes for disabled state.
- `enabled = true`: core fields validated; provider options delegated to the
  registered adapter. Invalid config returns `DecisionError::Config`
  (diagnostic) and is never silently treated as disabled.
- Explicit startup degradation on config error is **not** automatic. Hosts may
  choose to surface the error and continue without decision hooks (BSH records
  `BuiltAgent::decision_error`), but the runtime API returns the error.
- Runtime outages are separate from config errors and fall back per contract
  (default LLM reasoning) without affecting LLM provider state.

## 6. ADR decisions

- **ADR-D1**: Place the subsystem in `react` (`react::decision`), not `agent`,
  so it sits at the runtime seam used by all hosts and does not depend on
  capability/agent layers. **Accepted, implemented.**
- **ADR-D2**: Startup-injected `Option<Arc<dyn DecisionEngine>>` / optional
  `DecisionHooks`; default `None`. **Accepted, implemented.**
- **ADR-D3**: Extensible provider adapter registry keyed by config `kind`;
  core ships only deterministic/mock; no mandatory or bundled network adapter;
  Jev is an opt-in adapter plugin. **Accepted, implemented.**
- **ADR-D4**: Contract registry is in-memory/static per runtime; exact version
  resolution; lifecycle Active/Deprecated/Retired. Persistence is out of scope.
  **Accepted, implemented.**
- **ADR-D5**: Separate `DecisionOutcome` (Recommended/Abstained/Escalated/
  Unavailable/InvalidResult) from `PolicyDisposition` (ShadowOnly/AutoAdopted/
  DeferredToPolicy/Rejected) and from `FallbackAction`. **Accepted, implemented.**
- **ADR-D6**: Binary corresponds to Jev Noul semantics only at the Jev adapter
  boundary; domain stays provider-neutral. **Accepted, implemented.**
- **ADR-D7**: Calibration/threshold data partitioned by contract, provider,
  model and version; stale/insufficient data falls back to uncalibrated or
  abstention. **Accepted, implemented.**
- **ADR-D8**: Journal is in-memory bounded by default with redaction, retention
  and scoped queries; event sink is pluggable for host audit/bus. Persistent
  audit storage is host-owned. **Accepted, implemented (in-memory).**
- **ADR-D9**: Integration in P2 is explicit call sites: ReAct tool ranking
  (shadow, then flagged low-risk reordering), model routing shadow, and
  pre-tool `action.safety` (shadow records only; flagged may block an unsafe
  tool call per contract policy). Other scenarios expose helpers; wiring them
  live remains gated on review. **Accepted, partially implemented.**
- **ADR-D10**: No self-trained models or online RL; offline benchmark and
  threshold fitting only. **Accepted.**

## 7. Source map & gap table (DM-01)

| Existing component | Current role | Decision integration status |
|---|---|---|
| `crates/agent/src/composition.rs` | model proposal parse/prompt/compose | unchanged; suitability helper available, approval still authoritative |
| `crates/capability/src/proposal.rs` | deterministic approve/resolve | authoritative boundary; ranking bypass regression test added |
| `crates/capability/{workspace,catalogue,provider}.rs` | discovery/provider/workspace boundary | not a decision registry; no second registry introduced |
| `crates/agent/src/policy/` | tool boundary policy | unchanged; decision has no authorization authority |
| `crates/react/src/engine/*` | ReAct loop | opt-in hooks (tool ranking once/turn, model routing before LLM); default no-op |
| `crates/react/src/llm/*` | LLM clients/capabilities | separate lifecycle; decision failures isolated |
| `crates/agent/src/agent/*` | Agent construction | `with_decision_runtime`; home `[decision]` loader; TOML builder + BSH + host executor wired |
| Ferris capability provider (#537) | capability extension infra | adapter seam ready; Ferris-hosted decision adapter lifecycle not wired (gap) |
| Bus/telemetry/trace | events/correlation | journal trace/task/turn/session correlation + pluggable event sink; bus bridge host-owned (gap) |

## 8. Quality measurement plan

Dataset format: JSONL cases (`BenchmarkCase`) with fixed task, label, contract
version and request. Runner compares LLM-only baseline, decision-only and hybrid
strategies. Report fields: Decision Accuracy, Task Success Rate, False
Acceptance Rate, Abstention Rate, ECE, Brier, p50/p95 latency, total tokens,
calls implied by tokens/provider usage, total and per-task cost; identity
(dataset/version/contract/provider/model/version/seed). Adoption is allowed only
when task success is non-inferior within a preset margin and cost, latency or
error rate shows a measurable improvement. Synthetic E2E test exists; real
labelled data benchmark is pending (no real-world benefit claimed).

## 9. Remaining proposed work

- Authoritative Jev protocol verification and fixture refresh.
- Ferris-hosted decision adapters: lifecycle/generation lease/unload tests with
  a real extension contribution (router already supports snapshot pinning and
  replacement/unload).
- Federation remote decision providers (DM-21): peer trust, data locality
  policy, remote failure contract; requires security review.
- Host bus/audit bridge for `DecisionEvent`.
- Live wiring of composition/result/delegation/loop integrations into agent
  call sites with approval-path review.
- Real dataset calibration/threshold fitting reports (DM-15 measurement).
