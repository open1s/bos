# BSH Generation Policy — ADR for issue #466

Status: **Phase 0 (code-path audit + ADR) and Phase 1 (internal
Context/Proposal/Provider/Coordinator/Validator/Audit plus the Off/Observe loop)
implemented.** Adaptive is deliberately absent: `agent::generation::Mode` has
exactly two variants, `Off` and `Observe`, and both leave the wire request
byte-identical to today.

This is the code-backed record for
[issue #466](https://github.com/open1s/bos/issues/466). It names the mount point,
the data flow from `LlmRequest` to `ProviderRequest`, the parameter-source
matrix the merge rules depend on, the config scope, the audit fields, and what
is honestly still missing. Public API diff: **zero** (§7).

## 1. Request lifecycle trace (Phase 0)

| Step | Symbol |
|---|---|
| Turn starts | `Agent::react` / `Agent::stream` (`crates/agent/src/agent/agentic/mod.rs`) → `ReActEngine` |
| Engine builds the request | `ReActEngine::prepare_context` (`crates/react/src/engine/mod.rs`), tools from `AgentReactContext` |
| **Mutable pre-send seam** | `ReActEngine` calls `ReActApp::before_llm_call(&mut LlmRequest, …)` (`crates/react/src/engine/mod.rs`) |
| Host adapter (BSH) | `impl ReActApp for AgentReActApp::before_llm_call` (`crates/agent/src/agent/context.rs`) — drains steers, applies `PluginRegistry::on_llm_request`, mints `request_id`, **runs the generation-policy round**, then triggers the observe-only `BeforeLlmCall` hook |
| Engine post-processing | `age_discovered_tools`, `fold_duplicate_bodies`, `ensure_context_fits` (`crates/react/src/engine/mod.rs`) |
| Provider request | `describe_provider_request` → `ProviderRequest` (`crates/agent/src/agent/agentic/mod.rs`); react copies fields onto the wire request |
| Wire | vendor adapter (`crates/react/src/llm/vendor/*.rs`), observed by the existing `model.request` observe hook |

So there is exactly one synchronous, in-place seam — `ReActApp::before_llm_call`
— and BSH already owns its implementation. No new React trait, method or field
was needed. The observe path (`crates/ferris-runtime/src/hooks.rs`,
`crates/bsh/src/extension/hooks.rs`) stays asynchronous and non-blocking; it is
*not* used as a decision channel (§2).

## 2. Two paths, never mixed

```
observe:  engine → Ferris observe(point, payload) → bounded queue (1024) → worker → extension
decision: engine → AgentReActApp::before_llm_call(&mut LlmRequest)
                 → agent::generation::GenerationPipeline
                 → PolicyCoordinator → PolicyValidator → Decision + Audit
                 → (Adaptive only, not in this build) write back → provider
```

The round is synchronous and allocation-light, bounded by a per-policy CPU
budget (`GenerationPipeline::shipped` → 5 ms). It never waits on the observe
queue, performs no I/O and holds no Ferris registry lock.

## 3. Module ownership

One new internal module, `agent::generation`
(`crates/agent/src/agent/generation/`), owned by the crate that owns the seam:

| File | Responsibility |
|---|---|
| `mod.rs` | Module contract and re-exports |
| `context.rs` | `PolicyContext`, `RequestFacts` — the read-only snapshot; `Param`, `ParamSource`, `Capability`, `ModelCapabilities`, `Reading` |
| `proposal.rs` | `PolicyProposal`, `Suggestion`, `ProposedValue` — one parameter, one tagged value |
| `provider.rs` | `GenerationPolicyProvider` trait and `PolicySet`, the immutable `(priority desc, id asc)` snapshot |
| `builtin.rs` | `FixedRulePolicy` (`builtin.fixed-rule`) — the shipped stateless rule |
| `coordinator.rs` | `PolicyCoordinator` — snapshot dispatch, panic/budget isolation, first-wins merge |
| `validator.rs` | `PolicyValidator`, `ValidationBounds`, `Rejection` — allowlist, capability, bounds/enum |
| `apply.rs` | `Mode`, `GenerationPipeline`, `Decision`, `Audit`, `Change`, `write_back` — the only sanctioned writer |

Why this crate and not `crates/bsh`: `AgentReActApp` *is* the BSH host adapter
(`crates/agent`), and the seam hands it `&mut LlmRequest`. Putting the
coordinator in `crates/bsh` would either duplicate the trait in `agent` or route
through a `dyn` boundary that adds nothing. `crates/bsh` keeps the policy *units*
and the config resolution — the split it already uses for hooks, plugins and
skills.

## 4. Parameter model and source matrix (Phase 0 finding)

Only two parameters are in scope: `temperature` and `reasoning_effort`. They are
decided independently; a temperature change never implies a reasoning-effort
change.

| Parameter | Config source (high → low) | Effective today | Explicit? |
|---|---|---|---|
| `temperature` | `workspace.agent.temperature` → coding default `CODING_TEMPERATURE = 0.2` | `AgentConfig.temperature: f32` (`crates/agent/src/agent/agentic/mod.rs`), always written as `Some` on the wire | no — the `Option` is gone by then |
| `reasoning_effort` | `workspace.agent.reasoning_effort` → model declaration (`declared_effort`) → not sent | `Option<ReasoningEffort>`, sometimes absent | no |
| `api_mode` | provider/model connection (`chat` / `responses` / `anthropic`) | `AgentConfig.api_mode` | fixed by the model; never a policy field |

Two facts the merge rules depend on, both verified against the code:

1. **Nothing in the repository declares per-model parameter capabilities.**
   There is no `supports_reasoning` / `supports_temperature` / model catalogue;
   the only per-model knowledge is `LlmClient::replays_reasoning_across_turns`.
   `ModelCapabilities` therefore defaults to `Unknown`, and the validator
   **refuses** an `Unknown` parameter (`Rejection::CapabilityUnknown`) instead of
   guessing. The one inference allowed is `ModelCapabilities::with_sent`: a
   parameter the request already carries is one the host sends, so it reads as
   `Supported`. An explicit `Unsupported` declaration outranks that inference.
   Practical effect today: `AgentConfig.temperature` is always written, so
   temperature is `Supported` at the seam, while a request that carries no
   reasoning effort is `Unknown` and cannot be talked into one.
2. **Explicitness is not visible on `LlmRequest`.** `AgentConfig.temperature` is
   a plain `f32`, so "the reader set 0.9" and "nobody set anything, take 0.2"
   are indistinguishable at the seam. `PolicyContext` therefore derives
   `ParamSource` from presence (`HostDefault` when the request carries a value,
   `ModelDefault` when it does not) and honours `RequestFacts::*_source` when the
   host does know. Carrying a real `UserExplicit` from the settings resolution
   into the seam needs an internal `Effective` flag that does not exist yet — see
   §11. Nothing can be lost by that gap today, because no shipped mode writes.

Priority order the coordinator and validator enforce, highest first:

1. reader's explicit value (a lock: a policy may never overwrite it — expressed
   as the parameter not being open, `Rejection::NotAllowed`);
2. host safety and provider/model capability constraints (bounds, enum, support);
3. the host's own build configuration (preset / coding default);
4. the coordinator's decision (deterministic policy priority, then policy id);
5. the provider's own default (nothing sent).

## 5. Mount point

```
AgentReActApp::before_llm_call
  ├─ steers → session                        (unchanged)
  ├─ plugins.on_llm_request                  (unchanged)
  ├─ request_id minted, generation_policy    ← new, Option<Arc<GenerationPipeline>>
  │     Off      : not entered at all (`mode().is_active()` is false)
  │     Observe  : build context → coordinator → validator → audit, mutate nothing
  └─ HookRegistry::trigger(BeforeLlmCall)     (unchanged, observe-only)
```

Wiring, all additive:

* `Agent` gains `generation_policy: Arc<GenerationPipeline>` (rkyv-skipped),
  built with `GenerationPipeline::shipped()` and shared across `Clone`.
* `Agent::set_generation_policy_mode`, `Agent::set_generation_policy_mode_name`
  (returns false for an unknown name rather than silently defaulting) and
  `Agent::generation_policy_decision`.
* `AgentReActApp::with_generation_policy` attaches it; an app built without it
  consults no policy and behaves exactly as before.
* `Agent::engine` passes the same handle, so a diagnostic reads the pipeline the
  turn actually ran.

## 6. Config scope (Phase 1)

There is **no** settings-file key and **no** environment variable yet. The mode
is set through the API above, which is what the Phase 1 tests exercise.

The settings surface — a `[agent] generation_policy` key, a Settings row and a
diagnostics view — belongs to Phase 2 together with Adaptive: publishing a
control whose only working value is "no effect" would be worse than not
publishing it. `Mode::from_name` accepts exactly `off` and `observe`; anything
else, including `adaptive`, is rejected so a typo cannot silently start mutating
requests.

## 7. Public API diff: zero

* `ferris-sdk`: untouched — no trait, type or manifest field added.
* `ferris-runtime` observe hooks: untouched — delivery semantics, queue
  capacity, batch size and drop accounting unchanged.
* `react`: untouched — `ReActApp`, `LlmRequest`, `ProviderRequest` and
  `ReActEngine` are not modified.
* `agent`: additive only — `pub mod generation`, `Agent::generation_policy*`,
  `AgentReActApp::with_generation_policy`. No existing struct field, method
  signature or behaviour changes; an agent that never enables a mode does not
  enter the seam.
* `bsh`: untouched by this phase.

## 8. Merge and validation rules (implemented)

Deterministic by construction:

* `PolicySet` sorts by `(priority desc, policy id asc)` when built, so the result
  cannot depend on registration order, `HashMap` iteration or thread scheduling.
  A duplicated id is collapsed, never dispatched twice.
* Per parameter, the **first** applicable suggestion in that order wins.
  `NoOpinion` (an empty suggestion list) never clears or resets a value.
* A policy suggestion is keyed by the parameter it *names*; a value filed under
  the wrong parameter is rejected (`Rejection::ParamMismatch`), never rewritten
  to match its slot.
* Validation runs in a fixed order and records exactly one reason:
  `NotAllowed` → `CapabilityUnsupported` / `CapabilityUnknown` → `OutOfRange`
  (temperature must be finite and inside the bounds, default `0.0..=2.0`;
  reasoning effort must be advertised unless `allows_unadvertised_effort`).
  A rejected value is never clamped.
* A policy that panics is caught; a policy that exceeds the per-policy budget
  (5 ms shipped) is discarded. Either way the round continues and the request
  keeps its own values (fail-open).
* `apply::write_back` is the single writer and it matches on `Validated`, which
  only the validator can produce. In Phase 1 nothing calls it.

## 9. Audit fields (implemented)

One `Decision` per observed round, kept in a bounded ring
(`DEFAULT_AUDIT_CAPACITY = 32`), dropping the oldest when full:

| Field | Meaning |
|---|---|
| `mode` | `off` / `observe` — what ran |
| `request_id` | joins the record to the send it shaped |
| `agent`, `model`, `intent` | who asked, of which model, classified how |
| `policies` | how many policies were dispatched |
| `proposals[]` | per policy: `policy`, `version`, `priority`, `confidence`, `explanation`, `suggestions[]`, `elapsed` |
| `failures[]` | per policy: `policy`, `kind` (`panicked` / `over-budget`), `elapsed` |
| `accepted[]` | `param`, value, winning policy, explanation code |
| `rejected[]` | `param`, advising policy, `rejection` reason code |
| `would_change[]` | `param`, `from`, `to`, `policy` — what an acting mode would have written |
| `elapsed` | whole-round cost |
| `applied` | always `false` in Phase 1, asserted by the tests |

`Decision::summary()` renders one line; `Decision::is_quiet()` says a round found
nothing to say. No prompt text, message body, credential or header is ever
copied into a record: `PolicyContext` carries identifiers, counts, enums and
numbers only.

## 10. Invariants proven by tests

| Invariant | Test |
|---|---|
| Off costs nothing, records nothing, sends the configured sampling | `apply::tests::an_off_pipeline_costs_nothing_and_records_nothing`, `agentic::tests::generation_policy_off_records_nothing_and_sends_the_configured_sampling` |
| Observe records what it would change and does not change it | `apply::tests::observe_records_the_change_it_would_make_without_making_it`, `agentic::tests::observing_generation_policy_records_without_changing_the_request` |
| A conversational turn draws no advice | `agentic::tests::observing_a_conversational_turn_records_no_change`, `apply::tests::a_non_action_turn_advises_nothing` |
| The record joins the send by `request_id` | `apply::tests::the_decision_carries_the_request_id_it_shaped`, `agentic::tests::observing_generation_policy_records_without_changing_the_request` |
| Merge is independent of registration order | `coordinator::tests::order_does_not_change_the_merge`, `…::a_higher_priority_policy_wins_regardless_of_registration_order` |
| `NoOpinion` never clears a value | `coordinator::tests::no_opinion_does_not_clear_a_value` |
| A panicking or over-budget policy cannot break the round | `coordinator::tests::a_panicking_policy_is_isolated`, `…::an_over_budget_policy_is_dropped` |
| Temperature and reasoning effort are decided independently | `coordinator::tests::parameters_merge_independently` |
| Locked, unknown-capability, unsupported, mismatched and out-of-range advice is refused with a reason | `validator::tests::*`, `apply::tests::a_reader_set_value_is_locked_and_never_advised_on` |
| An unknown capability reads as "not settable" | `validator::tests::an_unknown_capability_is_not_settable`, `apply::tests::an_unsent_parameter_is_not_settable_and_says_so` |
| Only a validated value can be written | `apply::tests::the_invalid_value_never_reaches_a_request` |
| Audit memory is bounded | `apply::tests::the_audit_is_bounded_and_keeps_the_newest` |
| The mode parser refuses typos | `apply::tests::mode_names_round_trip_and_reject_typos`, `agentic::tests::observing_generation_policy_records_without_changing_the_request` |

## 11. What is deliberately absent (roadmap)

* **Reader explicitness inside BSH** — `Effective` has no
  `temperature_explicit` flag, so the seam cannot yet mark a reader-chosen
  temperature as `UserExplicit`. The lock itself is implemented and tested; only
  the wiring from the settings resolution is missing. It must land before
  Adaptive, because that is the mode in which the lock protects the reader.
* **Phase 2 — Adaptive**: add `Mode::Adaptive` behind an explicit operator
  setting, call `apply::write_back`, and publish the settings row plus the
  diagnostics view over `Audit`.
* **Phase 3 — Ferris lifecycle**: bind policy registration to
  `ExtensionManager` activation/lease so a builtin policy can be loaded,
  invoked and unloaded through the existing runtime path; evaluate
  declarative/Extism/Wasm/Process/Cordis synchronous execution only after a
  measured budget argument exists.
* **Phase 4 — feedback calibration**: per-model effect statistics, shadow
  comparison, rollback. No online learning in this design.
* **Not implemented, on purpose**: learned/task-driven policies,
  Top-P/verbosity/`max_output_tokens` policies, and any strategy that inspects
  message text. `PolicyContext` has no message content to inspect.
