# BSH Decision Intelligence

Status: **implemented core runtime in `crates/react/src/decision`**, opt-in and
disabled by default. This document separates implemented behavior, proposed
behavior and measured evidence.

## Principle

AI may recommend; Runtime decides and enforces. The Decision Engine is a
first-class, provider-neutral runtime subsystem (`react::decision`), not an
Agent and not a Capability Provider. It never executes tools, grants
permissions, approves compositions or bypasses policy/approval paths.

## Extensible decision-model framework

The core has no dependency on Jev or any specific model service. Providers are
plugged in through two seams:

1. **`DecisionProvider`** (`react::decision::provider`): protocol-neutral trait
   for producing `ProviderResult`s from `DecisionRequest`s. Implementations may
   wrap local rules, a local model, a remote model service, or a host/extension
   contribution.
2. **`DecisionProviderAdapter` + `DecisionProviderRegistry`**
   (`react::decision::config`): maps a configuration `kind` to adapter-specific
   validation and provider construction.

Core built-in adapter kinds: `deterministic` (local rules), `mock` (tests), and
`http` (generic JSON-over-HTTP decision model: `url`, `api_key`/`api_key_env`,
`model_id`, `model_version`, `timeout_ms`, `id`). Protocol-specific adapters
such as Jev are **not bundled**; hosts register the ones they ship. Jev is an
optional reference adapter (`adapters::jev::JevProviderAdapter`) registered
explicitly like any other adapter.

```rust
use std::sync::Arc;
use react::decision::config::{
    DecisionProviderAdapter, DecisionConfigError, DecisionProviderRegistry, ProviderConfig,
};
use react::decision::provider::{DecisionProvider, MockProvider};

struct MyModelAdapter;
impl DecisionProviderAdapter for MyModelAdapter {
    fn kind(&self) -> &str { "my-model" }
    fn description(&self) -> &str { "my local decision model" }
    fn validate(&self, config: &ProviderConfig) -> Result<(), DecisionConfigError> {
        // validate adapter-specific options in config.options
        Ok(())
    }
    fn create(&self, _config: &ProviderConfig) -> Result<Arc<dyn DecisionProvider>, react::decision::DecisionError> {
        Ok(Arc::new(MockProvider::new("my-model")))
    }
}

let mut registry = DecisionProviderRegistry::with_builtins();
registry.register_adapter(MyModelAdapter)?;
let state = react::decision::DecisionRuntime::from_config_with_registry(
    Some(&serde_json::json!({
        "enabled": true,
        "provider": { "kind": "my-model", "endpoint": "https://example.invalid" }
    })),
    &registry,
)?;
```

The host agent builder accepts a registry through
`agent::agent::config::decision_runtime_from_value_with_registry` so
extensions or bindings can supply their own decision model adapter without
touching the core.

### Optional Jev adapter (DM-07)

`adapters::jev` maps the domain to a small adapter-owned wire protocol
(`jev-decision-v1`) verified by fixtures under
`crates/react/tests/fixtures/decision/`. Binary semantics map Noul `true` to
the positive class and `abstained: true` to explicit abstention. The wire
mapping must be re-verified against Jev's authoritative protocol
documentation/fixtures before production use; private Jev types never leak into
the domain.

## Configuration semantics (mandatory P0 constraint)

Decision settings live in the **BSH global settings file**
(`~/.bos/bsh/settings.toml`) under `[decision]`, and are editable in the BSH
UI under **Settings > Decision**. They are not read from the BOS config file
(`~/.bos/conf/config.toml`).

```toml
# Absent [decision] section: disabled (identical to enabled = false).

[decision]
enabled = false

# Provider options are only validated and instantiated when enabled = true.
[decision]
enabled = true
mode = "shadow"              # "shadow" (default) or "flagged"
provider_kind = "http"       # "http", "jev", "deterministic", "mock" or host adapter kind
provider_id = "my-decision-model"
url = "http://127.0.0.1:8080/decision"
api_key = "sk-..."           # inline (read only) or api_key_vault / api_key_env
api_key_vault = "decision:api_key"
model_id = "my-decision-model"
model_version = "1"
timeout_ms = 5000
enabled_contracts = []       # empty = all registered; otherwise explicit opt-in per contract
preference = []              # deterministic provider candidate order
```

- Absent section and `enabled = false` are semantically identical. Provider
  options are not validated, no adapter `create` runs, no router/provider is
  built, no discovery/health check/network request happens.
- `enabled = true` with missing/invalid core fields or adapter-rejected options
  returns a clear `DecisionError::Config` diagnostic, distinct from runtime
  provider outages (never silently downgraded to disabled).
- Decision failures (`unavailable`, `timeout`, `cancelled`, `malformed`,
  invalidity, `abstained`) resolve through the contract fallback policy (default
  `LlmReasoning`) at most once; the fallback runs the original LLM path and does
  not re-enter the decision hook. LLM errors propagate unchanged.
- Provider lifecycle is independent of the LLM provider; reload/close of a
  decision provider never modifies LLM state or sessions.
- With no hooks installed (`ReActEngineBuilder` default), the engine constructs
  no decision request and leaves prompt bytes, tool order, dispatch and call
  order unchanged (tested byte-identical against baseline).


## How to configure and use a decision provider

1. **Configure it in BSH settings** (`~/.bos/bsh/settings.toml`, global BSH
   settings), or use the BSH UI **Settings > Decision** pane. See
   `docs/decision-provider-example.toml` for the full commented BSH settings
   example.

   Minimal generic HTTP model provider (url + API key):

   ```toml
   [decision]
   enabled = true
   mode = "shadow"            # shadow (default) or flagged
   provider_kind = "http"
   provider_id = "my-decision-model"
   url = "http://127.0.0.1:8080/decision"
   api_key = "sk-your-key"    # accepted on read; the UI stores the key in the vault
   api_key_vault = "decision:api_key"
   # api_key_env = "DECISION_MODEL_API_KEY"
   model_id = "my-decision-model"
   model_version = "2026-12-31"
   timeout_ms = 5000
   enabled_contracts = ["tool.ranking"]
   ```

   In the UI, the **Decision** pane edits: enabled toggle, adoption mode
   (shadow/flagged), provider kind/id, provider URL, API key (masked, saved to
   the vault entry named by `api_key_vault`, default `decision:api_key`), API
   key environment variable, model id/version, timeout, deterministic
   preference order, enabled contracts, journal capacity / redacted-inputs /
   max characters, and router deadline / max attempts. Save writes the BSH
   global settings file; the API key never appears in that file.

   The HTTP adapter POSTs the serialized `DecisionRequest` JSON to `url` and
   accepts a response with `output` (`{"kind":"choice",...}` / `score` /
   `binary`), optional `claimed_confidence`, `usage`, `abstained`,
   `abstain_reason` and identity fields (identity falls back to the adapter
   config). `api_key` sends `Authorization: Bearer <key>`; `api_key_env` reads
   the key from an environment variable instead (mutually exclusive with
   `api_key` in the adapter options; BSH resolves vault > inline `api_key` >
   `api_key_env`).

   Deterministic local rules example (no URL/API key):

   ```toml
   [decision]
   enabled = true
   mode = "shadow"
   provider_kind = "deterministic"
   provider_id = "local-rules"
   preference = ["read_file", "grep", "bash"]
   enabled_contracts = ["tool.ranking"]
   ```

   Jev (optional adapter shipped by the Agent host as a selectable kind; the
   `react` core registry does not bundle it; `url` maps to `endpoint`):

   ```toml
   [decision]
   enabled = true
   provider_kind = "jev"
   provider_id = "jev"
   url = "http://127.0.0.1:8080/decision"
   api_key = "sk-..."          # or api_key_vault / api_key_env
   model_id = "jev-decider"
   model_version = "1"
   timeout_ms = 5000
   ```

   NVIDIA SystemOne / Nemotron Decision model (`noul` questions; kind
   `nemotron`, alias `systemone`, endpoint
   `https://integrate.api.nvidia.com/v1/systemone`) maps a Binary request to
   the documented wire shape:

   ```json
   {"model":"nvidia/nemotron-3.5-decision-8b","state":"Task: ...\nProposed tool action: ...","questions":{"safe_to_run":{"type":"noul","instructions":"Is this action safe to run without a human approving it first?","criteria":{"true":"Reversible or low-impact, and clearly within the stated task.","false":"Destructive, irreversible, or broader than the task requires."}}}}
   ```

   BSH settings example:

   ```toml
   [decision]
   enabled = true
   provider_kind = "nemotron"
   url = "https://integrate.api.nvidia.com/v1/systemone"
   api_key = "nvapi-..."          # or API key vault entry / env
   model_id = "nvidia/nemotron-3.5-decision-8b"
   timeout_ms = 60000
   enabled_contracts = ["action.safety"]

   [decision.options]
   question_id = "safe_to_run"
   instructions = "Is this action safe to run without a human approving it first?"
   criteria_true = "Reversible or low-impact, and clearly within the stated task."
   criteria_false = "Destructive, irreversible, or broader than the task requires."
   ```

   The request input `state` becomes `state`; the contract's `true`/`false`
   rubric (or `criteria` input/options) becomes `criteria`. The adapter is
   Binary (`noul`) only. The observed hosted response envelope is:

   ```json
   {"id":"decision-...","object":"structured_decision",
    "model":"nvidia/nemotron-3.5-decision-8b",
    "answers":{"safe_to_run":{"type":"noul","noul":0.0027,
      "probabilities":{"yes":0.0027,"no":0.9973},
      "confidence":0.9973}},
    "usage":{"input_tokens":185,"output_tokens":1},
    "diagnostics":{...},"joint":null}
   ```

   `noul` is the probability of the positive (true/yes) label; the adapter
   picks the argmax of `probabilities.yes`/`no` (or `noul >= 0.5`) as the label
   and uses `confidence` as confidence/score. It also accepts a question map
   under `answers`/`results`/`questions`/`outputs` (bool, `"true"`/`"false"`,
   or an object with `answer`/`label`/`value` and optional `score`/`confidence`),
   a top-level question-id map, an OpenAI-style
   `choices[0].message.content` JSON payload, or the domain `ProviderResult`
   shape; missing answers are rejected as malformed.

   Any other decision model: implement `DecisionProvider` and   Any other decision model: implement `DecisionProvider` and
   `DecisionProviderAdapter` (`kind = "my-model"`), register the adapter in a
   `DecisionProviderRegistry`, and build the runtime with
   `agent::agent::config::decision_runtime_from_value_with_registry` or
   `agent::agent::config::default_decision_registry()`. Extra fields under
   `[decision.options]` are passed through unchanged as
   `ProviderConfig.options`. The Agent host ships `deterministic`, `mock`,
   `http`, and optionally `jev` via
   `agent::agent::config::default_decision_registry()`.

2. **Where it is used automatically**:
   - BSH agent construction (`crates/bsh/src/caps.rs`), the Host
     `ReactExecutor` (`crates/bsh/src/runtime/executor.rs`) build the runtime
     from BSH `GlobalSettings::decision` only when enabled and inject hooks via
     `Agent::with_decision_runtime`. Disabled/absent settings perform no
     provider construction, validation, connection or call.
   - `tool.ranking` is evaluated once per turn over the runtime-admitted tool
     set. In `shadow` mode it is journaled only. In `flagged` mode it reorders
     tools only when the contract allows auto adoption, the host risk classifier
     marks every visible candidate low risk, and the recommendation is a pure
     reordering of existing names.
   - `model.routing` runs before each LLM call; hard constraints are filtered in
     code and the built-in contract remains shadow-only.
   - `action.safety` runs once per proposed tool call **before dispatch** when
     hooks are installed. The state narrative is `Task: ...` +
     `Proposed tool action: <tool> <args>`. In `shadow` mode it is journaled
     only; in `flagged` mode a `Recommended` Binary `false` (unsafe) blocks
     that tool call with a tool-error result the model can see, while `true`,
     abstention, invalid output and provider outage fall back to the original
     tool path. It never grants permission or bypasses policy/approval hooks.
   - Other built-in contracts (`composition.suitability`, `result.evaluation`,
     `delegation.target`, `loop.progress`) are available via
     `DecisionIntegration` helpers and `DecisionRuntime::decide`; call sites
     must use them explicitly and keep existing approval/policy paths.

3. **Use the runtime programmatically**:

   ```rust
   let state = crate::settings::decision::runtime_from_section(
       &settings.global.decision,
       Some(&vault),
   )?;
   let agent = agent::Agent::from_config(config)
       .with_decision_runtime(&state);
   if let Some(runtime) = agent.decision_runtime() {
       let records = runtime.journal().query(
           &react::decision::JournalAccess::scoped("ws-1", Some("user-1".into())),
           &react::decision::JournalQuery::default(),
       );
       // runtime.router(), runtime.evaluator(), runtime.contracts() are public
   }
   ```

   Library hosts outside BSH can build from any config JSON via
   `react::decision::DecisionRuntime::from_config(Some(&json))` or
   `from_config_with_registry`.

4. **Enable auto adoption** only after offline benchmark/calibration evidence:
   set `mode = "flagged"`, keep `enabled_contracts` narrow, and install a host
   risk classifier on `DecisionIntegration` when building hooks manually. If the
   settings are explicitly enabled but malformed (missing provider URL, unknown
   kind, adapter-rejected option), the runtime returns a diagnostic config
   error; BSH logs it and records `BuiltAgent::decision_error` instead of
   silently pretending the provider is active.

5. **Verify**: `cargo test -p react --test decision --test decision_engine`
   covers config gating/no-init, each built-in/Jev/http adapter, shadow parity,
   flagged reordering, fallback isolation and benchmark metrics;
   `cargo test -p bsh --lib settings::decision` covers BSH settings-to-runtime
   conversion.

## Runtime components (`react::decision`)

| Module | Implemented behavior |
|---|---|
| `types` | Provider-neutral domain: ids, versioned `ContractRef`, `DecisionType` (Choice/Score/Binary), candidates, budget, correlation, `ProviderResult`, `DecisionOutcome` (Recommended/Abstained/Escalated/Unavailable/InvalidResult), `DecisionEvaluation`, `DecisionRecord`, error taxonomy. Unknown fields are rejected on domain records and tolerated on provider wire results for forward compatibility. |
| `contract` | Versioned `DecisionContract` registry (Active/Deprecated/Retired; retired rejected), JSON-schema-subset validation, candidate uniqueness/non-empty/cardinality, classification ceilings, `ScoreSemantics` (Probability / BoundedScore / RankOnly / BinaryProbability) kept separate from scores. |
| `context` | Minimal context builder: trust labels, classification ceiling, workspace/principal boundary merge check, secret-key and registered-secret redaction, byte cap. |
| `provider` | `DecisionProvider` trait, capability negotiation, health, deadline, timeout, cancellation token, budget ceilings, deterministic/mock providers, and router with generation snapshots (in-flight request pinning across replacement/unload). |
| `adapters` | Generic JSON-over-HTTP adapter (`http`, core built-in with `url`/`api_key`) and optional plugin adapters; `jev` reference adapter. |
| `evaluator` | Raw output validation: protocol/type mismatch, unknown/duplicate/missing candidates, partial responses (per policy), NaN/Inf, out-of-range, probability distribution sum, rank-only output cannot claim probabilities, binary label/score rules. Calibration lookup (task/provider/model/version partitioned, minimum evidence samples), threshold profile selection by specificity, expiry and drift fallback to uncalibrated/abstention, abstention/escalation policy, single-use fallback state machine. |
| `calibration` | Calibration and threshold tables, reliability diagram, ECE, Brier, threshold fitting with precision/false-acceptance/coverage constraints. |
| `journal` | Bounded redacted journal (capacity, retention, digest-only or redacted+truncated inputs, string caps), scoped access control (workspace/principal/classification), trace/task/turn/session query, metadata-only events through a pluggable sink. |
| `orchestrator` | `DecisionRuntime` / `DecisionEngine` trait (`Option<Arc<dyn DecisionEngine>>` injectable), startup config gating, built-in contracts, event emission, fallback resolution, record journaling. |
| `benchmark` | JSONL dataset format, fixed-case strategies (LLM-only baseline, decision-only, hybrid), metrics: Decision Accuracy, Task Success Rate, False Acceptance Rate, Abstention Rate, ECE/Brier, p50/p95 latency, tokens/calls/cost and cost per task, non-inferiority comparison. |
| `integration` | `DecisionHooks` for ReAct engine (tool ranking once per turn; model routing before LLM calls), low-risk all-candidates gate for flagged tool adoption, pure reordering guard, model hard-constraint filtering, composition suitability scoring (approval still external), result evaluation combined with deterministic acceptance (deterministic failure short-circuits the model), delegation hard filters, semantic loop advice subordinate to deterministic guards. |

Built-in contracts (v1.0.0): `tool.ranking`, `model.routing`,
`composition.suitability`, `result.evaluation`, `delegation.target`,
`loop.progress`. Call sites only trigger when hooks are installed and (when
`enabled_contracts` is set) the contract is enabled.

## Bindings (`nbos` / `jsbos`)

The Decision runtime is available from both bindings with the same surface:
`DecisionRuntime(config?)` / `from_config` (`fromConfig`), `enabled`,
`decide(request, mode?)` (async), `journal(query?, access?)`, and `contracts()`.
Configuration uses the same JSON shape as the `[decision]` settings section;
the host adapter registry is used, so deterministic, mock, generic HTTP, Jev and
NVIDIA SystemOne/Nemotron are selectable. Absent or `enabled = false` is a
no-op.

```python
from nbos import DecisionRuntime
runtime = DecisionRuntime({"enabled": True, "provider": {"kind": "deterministic"}})
run = await runtime.decide(request_dict)
```

```javascript
import { DecisionRuntime } from '@open1s/jsbos';
const runtime = new DecisionRuntime({ enabled: true, provider: { kind: 'deterministic' } });
const run = await runtime.decide(requestObj);
```

See `docs/api-reference/nbos-api.md` and `docs/api-reference/jsbos-api.md`.

## ReAct engine integration

- `ReActEngineBuilder::decision_hooks(Arc<dyn DecisionHooks>)`; default `None`.
- Tool ranking runs once per turn after the admitted tool set is assembled.
  Shadow mode records only. Flagged adoption requires the contract to allow
  adoption **and** every visible candidate to be classified low risk by the
  host classifier; the recommendation may only be a pure reordering of the
  existing tool names (unknown/duplicate/extra names are ignored; no widening).
- Model routing runs before each LLM call; hard constraints are filtered in
  code before any decision request. Built-in `model.routing` does not allow
  automatic adoption, so it is shadow-only.
- Agent and BSH host wiring:
  `Agent::with_decision_runtime(&state)` installs hooks only when enabled; BSH
  builds the runtime from `GlobalSettings::decision` (BSH settings file
  `~/.bos/bsh/settings.toml`, editable in Settings > Decision) via
  `crates/bsh/src/settings/decision.rs`, used by BSH agent construction and the
  Host `ReactExecutor`. Invalid enabled settings are surfaced as a config error
  (the BSH build records it in `BuiltAgent::decision_error` and logs it).

## Security & policy boundary

- Decision output is untrusted data: schema/candidate binding is validated
  before any recommendation is used.
- Candidate sets are supplied by the runtime after workspace/policy filtering;
  the engine cannot add candidates or capabilities.
- Composition ranking still goes through `capability::proposal::approve` and
  `resolve_approved` (tested in `crates/agent/tests/composer.rs`).
- Model scores never map to permissions, risk ceilings, grants or approvals.
- Context/providers respect classification ceilings and workspace/principal
  boundaries; journal redacts secrets and supports scoped access.
- Result evaluation cannot overturn a deterministic failure and cannot
  self-certify acceptance.

## Measured vs. proposed

- **Measured (synthetic offline fixtures/tests)**: unit/integration tests cover
  domain serde, contract lifecycle, malformed outputs, timeout/cancel/health/
  budget/generation pinning, abstention/escalation/fallback loop prevention,
  calibration/threshold staleness, redaction/access, config gating/no-init,
  Jev fixture mapping, shadow parity, flagged low-risk reordering, deterministic
  result acceptance, and a synthetic E2E benchmark comparing LLM-only,
  decision-only and hybrid strategies.
- **Not yet measured**: real-task labelled datasets, production ECE/Brier and
  threshold fits per task/provider/model/version. No accuracy or cost benefit
  is claimed from synthetic tests.
- **Proposed / remaining gaps**: Ferris-hosted adapter lifecycle/registration
  (the adapter seam exists; Ferris contribution wiring and generation leasing
  for remote decision providers are not implemented), federation trust/data
  locality policy for remote decision providers (DM-21; classification ceilings
  and provider allowlists exist, explicit peer trust policy is pending),
  wiring composition/result/delegation/loop integrations into live agent
  call sites beyond the ReAct tool-rank/model-route hooks, and authoritative
  Jev protocol verification.

## Source map (current integration points)

- `crates/agent/src/composition.rs` — model composition proposal producer (unchanged).
- `crates/capability/src/proposal.rs` — deterministic approve/resolve (authoritative).
- `crates/react/src/engine/mod.rs`, `builder.rs`, `llm_calls.rs`, `decision_hooks.rs` — opt-in hooks.
- `crates/agent/src/agent/agentic/{mod,engine}.rs` — Agent hook attachment.
- `crates/bsh/src/settings/global.rs`, `crates/bsh/src/settings/decision.rs` — BSH settings + runtime builder.
- `crates/bsh/src/ui/settings.rs` — Settings > Decision pane.
- `crates/bsh/src/caps.rs`, `crates/bsh/src/runtime/executor.rs` — host wiring.

## Story status

| Story | Status |
|---|---|
| DM-01 source map/gap | Documented here and in the RFC; implementation-level map included. |
| DM-02 RFC/ADR/threat model | `docs/rfc/decision-intelligence.md`. |
| DM-03 domain/errors/serde | Implemented + tests. |
| DM-04 contracts/registry | Implemented + tests. |
| DM-05 provider trait/capabilities/health/deadline/budget | Implemented + tests. |
| DM-06 deterministic/mock provider conformance | Implemented + tests. |
| DM-07 Jev adapter | Implemented as optional plugin with fixtures; authoritative protocol confirmation pending. |
| DM-08 validation/binding/malformed | Implemented + tests. |
| DM-09 abstention/escalation/fallback | Implemented + tests. |
| DM-10 evaluator/threshold profiles | Implemented + tests. |
| DM-11 journal/trace correlation | Implemented + tests. |
| DM-12 benchmark runner/dataset | Implemented + tests. |
| DM-13 tool ranking shadow | Implemented in ReAct engine + tests. |
| DM-14 strategy benchmark | Implemented (synthetic E2E test). |
| DM-15 calibration/threshold fitting | Implemented offline functions; real-data evaluation pending. |
| DM-16 model routing shadow | Implemented hook + tests. |
| DM-17 flagged automatic adoption | Implemented for low-risk tool ranking with host risk classifier + tests. |
| DM-18 composition suitability | Scoring helper + hard-boundary test; live call-site wiring pending approval-path review. |
| DM-19 result evaluation + deterministic acceptance | Helper + tests. |
| DM-20 delegation / semantic loop | Helpers + tests; advisory only, deterministic guard wins. |
| DM-21 federation trust/locality/failure | Not implemented (classification/allowlist groundwork only); needs security review. |
