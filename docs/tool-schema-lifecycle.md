# BSH Tool Schema Lifecycle — audit and measured decisions (issue #465)

Status: audited; the derivation correction (F1), the name tie-break (F7), the
ageing passes (F8-F12), the inject-path dedup (F13) and the hosted-entry dedup
(F14) landed, no new cache added. This document is the lifecycle map the issue
asks for, the evidence behind each decision, and the report format for any
follow-up.

The standing rule this document defends: there are **three** separable things,
and conflating them is how a "schema optimization" turns into a correctness bug.

| # | Thing | Where it lives | Lifetime |
|---|-------|----------------|----------|
| 1 | Conversation history (`LlmMessage::AssistantToolCall`, `ToolResult`, reasoning, user/assistant text) | `AgentSession` (`crates/agent/src/session.rs`), persisted | The conversation. Never deduplicated, never rewritten |
| 2 | Per-request provider tool definitions | `ProviderRequest::tools` + `AgentReactContext::tools`, built per turn in `fill_model_tools` (`crates/agent/src/agent/agentic/engine.rs:221`) | One provider call each; every provider API requires the full definitions, so an internal reference cannot replace them |
| 3 | Internal schema materialization: `Arc<dyn Tool>::json_schema()`, `ToolRegistry::schema_cache`, `LlmTool.parameters` | `crates/agent/src/tools/registry.rs`, `crates/react/src/llm/types.rs:753` | One registration's cache entry, or one derived array |

Only (3) is cacheable. (2) costs what the provider is sent; (1) is not a schema
store at all.

## 1. Lifecycle map

Registration to wire, with the owner of each step:

| Step | Owner / call site | What it does to the schema |
|---|---|---|
| Register | `ToolRegistry::register` / `register_async` — `crates/agent/src/tools/registry.rs:110`, `:125` | Rejects a duplicate name across **both** maps, calls `json_schema()` **once**, stores the value in `schema_cache` (a `DashMap` keyed by name) |
| Derive catalogue | `Agent::all_tools` — `crates/agent/src/agent/agentic/mod.rs:1839` | Registry sync, registry async, live-overlay sync, live-overlay async; one `json_schema()` per registration **per call**; name-sorted (stable) then de-duplicated, registry first |
| Derive names | `Agent::capability_tool_names` — `mod.rs:1914` | Names only, same set and precedence as the array; no definition materialized |
| Scope | `Agent::scope_candidates` — `mod.rs:1671` | Removes policy-withheld names (deferred / MCP / host-deferred), then the discovered names the conversation stopped using when the request is over its ceiling (§4 F8), then `split_for_intent` (`crates/react/src/tool/admission.rs:180`) |
| Admit | `Agent::admit_model_tools` — `mod.rs:1786` → `admission::admit` | Prices every candidate with `LlmTool::schema_bytes` (`crates/react/src/llm/types.rs:794`), keeps required tools, withholds to the byte budget; at most two passes; publishes the withheld names into `schema_withheld` (`mod.rs:1816`) |
| Age history | `ReactSession::age_context` — `crates/react/src/engine/mod.rs:2086`, `crates/agent/src/agent/context.rs:2798` | Folds every older duplicate tool-result and skill body into a stub on every step (§4 F9, F10); over the ceiling, and before compaction, also ages a skill body the conversation stopped using (§4 F12) |
| Age discoveries | `age_discovered_tools` — `crates/react/src/engine/mod.rs:390`, called before each step in `react_loop` (`:848`) and the streaming loop (`:1686`), record in `SchemaBudget::expire_aged` (`schema_budget.rs:268`) | A definition `find_tool` revealed and the model never called leaves the array after `AGED_DISCOVERY_IDLE`; the array the turn was admitted keeps every definition. Budget bytes go back with it (§4 F11) |
| Expose | `Agent::model_tools` (`mod.rs:1896`), `Agent::tool_admission`, `fill_model_tools` (`engine.rs:221`) | The admitted array, plus hosted `web_search` and `find_skill` when their gates hold, then name-sorted |
| Snapshot | `CtxAssembly` → `ProviderRequest` (`crates/bsh/src/runtime/context_assembly.rs`), `agent.set_provider_request` | One immutable typed request per turn; adapters serialize **that** value |
| Discover | `find_tool` — `crates/agent/src/agent/agentic/discovery.rs:520`, budget in `crates/react/src/engine/schema_budget.rs` | Reads the registry, the live overlay and `schema_withheld`; a reveal is priced against the turn's budget |
| Validate | `run_sync` / `run_async` — `registry.rs:388`, `:319` | Reads `schema_cache`; on a miss generates once and inserts, then `validate_args` |
| Identity | `tool_schema_digest` — `crates/bsh/src/runtime/context_prepare.rs:256`; revision label `tool-definitions-v1` | Digest of the catalogue, computed once per turn |
| Meter | `crates/bsh/src/caps.rs:2000` build path, `crates/react/src/telemetry/composition.rs:82` | Admission bytes, `schema_chars` / `withheld_chars`, per-tool bytes |

**Generated once or repeatedly?** (the question the issue asks explicitly)

| Boundary | Generated | Cached |
|---|---|---|
| Registration | once per registration | stored, per registry |
| Argument validation | 0 further generations | hit on `schema_cache`; a `ToolRegistry::clone` starts empty, so its first validation regenerates once |
| Catalogue derivation (`all_tools`, `model_tools`, `tool_admission`) | once per registration per derivation | not cached — see §4 F3 |
| Admission pricing | once per candidate per pass | not cached; the price is `name + description + parameters.to_string()` |
| Wire serialization | once per provider call | not cached, cannot be: the provider is sent the definitions |
| Turn identity digest | once per turn (`serde_json::to_string` of the catalogue) | not cached |

Per turn a request therefore derives the catalogue up to four times: the
admission decision, the host's meter (`caps.rs`), the tool digest, and the
engine's own `fill_model_tools`. That is the repetition the issue is about, and
the measurements in §3 bound what each derivation costs.

## 2. Correctness and invalidation audit

- **Is a registration's schema immutable?** The contract is yes, and every tool
  the platform registers honors it structurally: `McpToolAdapter`,
  the capability shim (`crates/agent/src/capabilities/shim.rs:257`), declarative
  extensions (`crates/agent/src/extensions/declarative.rs:252`) and extension
  agents (`crates/bsh/src/extension/agent.rs:609`) all return a **clone of a
  stored `Value`**. Built-in tools build their schema with `json!` from
  constants, so repeated calls are equal. `json_schema()` returns `Value`, not
  `Result`: there is no failure path and no fallback that could hide one.
  **A tool that violated the contract would diverge silently**, and that is why
  it is stated as a contract rather than defended against: `all_tools` calls
  `json_schema()` on every derivation while validation reads the cached copy, so
  a tool that returned a different schema per call would be advertised with the
  new one and validated against the registered one. No such tool exists in the
  tree — the families above clone a stored `Value`, and the built-ins build from
  constants — and a re-validation on every call to catch one would trade the
  cache's only measured saving (one generation per validation) for a check no
  in-tree implementation can fail.
- **Replacement / removal.** `register` refuses a name that already exists, so a
  replacement is always `remove` then `register`; removal drops the cache entry
  and the MCP mark (`registry.rs:140`). A name that comes back is a new
  definition, validated against its own schema. The live overlay follows the
  same rule, and both its removal and its replacement invalidate the cached
  catalogue, so the next derivation sees the new set — pinned by
  `a_live_tool_removal_and_replacement_reach_the_catalogue`.
- **Clone semantics.** `ToolRegistry::clone` deliberately starts with an **empty**
  `schema_cache` (`registry.rs:79-90`), so no clone can share or inherit a stale
  entry, and the cost of a clone is one regeneration per tool on first
  validation — not per request. Pinned by
  `a_clone_starts_with_an_empty_schema_cache`, which counts schema builds: one
  at registration, none on a validation that hits the cache, one more on the
  clone's first validation. `Agent::clone` clones the registry `Arc`, so
  clones of one agent share the same immutable catalogue and its cache;
  `try_add_tool` goes through `Arc::make_mut`, so an agent that registers after
  being cloned gets its own deep-copied registry.
- **Same-name precedence.** `all_tools` pushes the build registry first, sorts
  stably by name, then dedups, so the built-in definition wins a name the live
  overlay also has; `capability_tool_names` reproduces the same set and order.
  Pinned by `capability_tool_names_lists_exactly_what_the_array_carries`. The
  engine build settles the same tie the same way (F7): an overlay tool whose
  name the build registry owns is not registered there, so the name that runs a
  call is the definition the request advertised. Pinned by
  `a_live_tool_does_not_take_over_a_built_in_name`.
- **Provider dialect.** The internal schema is provider-neutral; conversion
  happens inside each adapter per call. There is no per-dialect cached
  projection, so a dialect change has nothing to invalidate.
- **Historical request snapshots are not durable.** The persisted conversation
  is `Session` (`crates/bsh/src/model.rs:754`, JSON under `~/.bos/bsh/sessions/`,
  plus the append-only history log written by `save_history`,
  `crates/bsh/src/store.rs:1714`): messages, and for each tool a `ToolEvent`
  (`model.rs:39`) holding the **name and output**, never the definition. The
  typed request — `ProviderRequest`, including `tools: Vec<LlmTool>`
  (`crates/react/src/llm/types.rs:1348`, `:1386`) — is built per turn in
  `context_assembly.rs:580` and dropped with the turn; the only holders found in
  the tree are test seams (`runner.rs:729`, `reliability_harness.rs:765`). So a
  replay can restore what was said and which tools ran, not the exact schema
  bytes of a past request. Nothing in this document assumes a durable historical
  snapshot, and none was added: durable request replay is a separate
  requirement, not a performance one. What *is* pinned is that an in-flight
  array is owned: `a_request_snapshot_keeps_its_definitions_across_a_live_mutation`
  holds the `prepare_context()` tool array, removes the live tool, and asserts
  the snapshot keeps its parameters while the next turn drops the name.
- **Admission and authorization.** Neither reads the cache. `admit` prices
  definitions and `ToolRegistry::execute` resolves a name against the live
  registration; a cache hit never authorizes a call.

### Finding F4 — the turn's schema digest covers the catalogue, not the array

`context_prepare.rs:256` hashes `serde_json::to_string(&agent.all_tools())`
under a comment that says "derived from the actual advertised tools". The
advertised array is `model_tools()` plus the hosted `web_search` and
`find_skill` entries, and it can change within a turn when `find_tool` reveals a
definition.

Not changed here, deliberately:

- The digest is computed **once per turn**, so it never described the per-step
  array anyway; a reveal changes the prefix and no digest is recomputed.
- Keying it on `model_tools()` would make the identity depend on intent
  classification (a conversation turn advertises only provider-owned tools), so
  consecutive turns of one conversation would fingerprint differently while the
  provider's cached prefix for the conversation/work transition changes for
  reasons the digest would then attribute to the tool set.
- The value is a turn-scoped identity, not a cache key that a provider honors;
  changing it changes persisted version strings for no safety gain.

If a per-request array identity is ever needed, it must be computed where the
array is final (`fill_model_tools`) and be additive (a new field), not a change
to this one.

## 3. Measurements

Method: the three probes below, on one machine, both in `--release` and in the
default debug test profile. Nothing here is a microbenchmark harness: each row
times a whole derivation over a real registry, which is what a turn calls.
Reproduce with:

```bash
# real BSH composition (48 tools, 28,019 definition bytes, 30,092-byte array)
cargo test --release -p bsh --lib -- --ignored --nocapture audit_probe_schema_lifecycle

# catalogue scaling: 8 / 64 / 256 tools of ~600 serialized bytes each
cargo test --release -p agent --lib -- --ignored --nocapture tool_schema_lifecycle_bench

# what the two ageing passes remove, and what they cost (F8, F9)
cargo test --release -p agent --lib -- --ignored --nocapture ageing_probe
```

### 3.1 Real BSH composition — 48 tools, 28,019 definition bytes, 30,092-byte array

| Operation, timed per call | debug | release | On the request path |
|---|---|---|---|
| `all_tools()` — derive the catalogue | 0.370 ms | 0.039 ms | yes: digest, host meter, engine |
| `capability_tool_names()` — **after this change** | 0.017 ms | 0.002 ms | yes: `context_prepare.rs:141`, activation |
| `capability_tool_names()` — before, projected from `all_tools()` | 0.366 ms | 0.036 ms | yes |
| `tool_admission()` — scope, `split_for_intent`, `admit` | 0.919 ms | 0.117 ms | yes, once per turn |
| `serde_json::to_string(all_tools())` — the turn digest | 1.205 ms | 0.069 ms | yes, once per turn |
| `tools.to_vec()` — `fill_model_tools`' clone | 0.300 ms | 0.030 ms | yes, once per turn |
| `schema_bytes` over the catalogue — one admission pricing pass | 0.219 ms | 0.043 ms | yes, inside `admit` |
| whole `build()` — 48 registrations, one `json_schema()` each | 911 ms | 1,243 ms | once per workspace |

Rows 2 and 3 are the fix, measured on one registry in one run: **0.366 → 0.017 ms
in debug (21×) and 0.036 → 0.002 ms in release (18×)**. The request bytes do not
change; `build()` is dominated by composition (MCP projection, shims, settings),
not by the 48 schema materializations it performs.

### 3.2 Catalogue scaling — synthetic tools of ~650 serialized bytes

`json_schema_calls` is what a **single** `all_tools()` derivation generates: it
equals the tool count at every size, i.e. derivation materializes one definition
per registration and caches nothing between derivations.

Release:

| tools | bytes | `json_schema()` per derivation | `all_tools` | names via array | names (after) | admission | serialize |
|---|---|---|---|---|---|---|---|
| 8 | 5,200 | 8 | 0.054 ms | 0.052 ms | 0.003 ms | 0.302 ms | 0.111 ms |
| 64 | 41,600 | 64 | 0.343 ms | 0.284 ms | 0.006 ms | 0.577 ms | 0.329 ms |
| 256 | 166,400 | 256 | 0.887 ms | 0.761 ms | 0.013 ms | 2.663 ms | 0.868 ms |

Debug:

| tools | `all_tools` | names via array | names (after) | admission | serialize |
|---|---|---|---|---|---|
| 8 | 0.232 ms | 0.225 ms | 0.024 ms | 0.863 ms | 0.674 ms |
| 64 | 1.337 ms | 1.120 ms | 0.024 ms | 1.847 ms | 2.643 ms |
| 256 | 3.910 ms | 3.890 ms | 0.089 ms | 12.051 ms | 9.538 ms |

The names path is flat: it reads `&str` names and clones them, so its cost
follows the name length, not the definition size. The derivation path grows
linearly with the catalogue in both profiles, which is the property that made
`capability_tool_names` the one worth correcting rather than optimizing.

What the numbers say:

1. **A catalogue derivation is a definition-by-definition materialization.** Its
   cost is the clone/serialize of every definition, not the `json!` macro.
2. **The correction is names.** `capability_tool_names` is on the request path
   (`context_prepare.rs:141`, extension activation) and only ever needed names.
3. **Everything else is bounded and small.** The dominant per-turn costs are the
   two serializations the host meter itself performs (`schema_chars`,
   `withheld_chars`) and the digest's full-array serialization; all three are
   published telemetry, not log-only, so they cannot be skipped or recomputed
   lazily without changing what a host reads.
4. **Provider request bytes do not move.** None of this changes what is sent:
   the array is the same definitions in the same order. Savings are internal
   CPU/allocation only, and are reported as such.

### 3.3 Ageing — what the two passes remove (F8, F9)

Release, one run of `ageing_probe`. Its history is a 48-tool catalogue under
`with_context_budget(10_000)` (4,000-token ceiling) whose seeded conversation
called ten tools once and `hot` for the twenty turns since, plus a history that
read one 4 KB file ten times:

| Pass | Before | After | Removed | Cost |
|---|---|---|---|---|
| F8 idleness ageing (tool array) | 31,104 B | 25,437 B | 18.2% (10 definitions withheld) | 0.500 ms for the whole admission |
| F9 duplicate folding (history) | 41,240 B | 5,385 B | 86.9% (9 duplicate bodies stubbed) | 0.044 ms for the pass |

The two rows are what a bloated request loses before anything is summarized, and
both numbers are the ones the passes are meant to produce: the array keeps every
definition the conversation is still using, and the history keeps one copy of
each repeated body plus a stub naming where the kept copy is. The array pass
costs its 0.5 ms inside an admission the turn already pays; the history pass
costs 0.044 ms and runs on every step (a duplicate costs bytes whether or not the
request happens to be long), so these are the savings a request gets before
anything is summarized.

A later run of `tool_schema_lifecycle_bench` on the same machine reproduced the
scaling rows of §3.2 within noise (`all_tools` 0.055 / 0.269 / 0.782 ms, names
0.001 / 0.004 / 0.012 ms at 8 / 64 / 256 tools), so F8/F9 did not move the
derivation cost that the earlier rows measured.

## 4. Findings and decisions

**F1 (fixed).** `capability_tool_names` projected names out of `all_tools()`, so
every request materialized every definition — including the `json_schema()` of
tools that are withheld from the request — to answer with names the registry
already held. It now enumerates the registries. Regression tests:
`naming_the_capability_set_materializes_no_schemas` (counts `json_schema()`
calls, fails on the old implementation) and
`capability_tool_names_lists_exactly_what_the_array_carries` (same set, same
precedence as the array).

**F2 (not changed).** A shared immutable schema would remove the remaining
per-derivation clone: `LlmTool::parameters` is an owned `Value`
(`crates/react/src/llm/types.rs:775`), so every derivation deep-copies every
definition. Changing it to `Arc<Value>` would touch every adapter and all four
language bindings' request types, which the issue's non-goals rule out ("no
broad rewrite of ... ProviderRequest, or provider adapters"). The measured cost
it would remove is in the table above; it is real but small next to a provider
call, and it would be its own change with its own compatibility review.

**F3 (measured, reverted).** Reading the catalogue's schemas from the registry's
`schema_cache` instead of calling `json_schema()` was implemented and measured:
`all_tools` went from 0.379 ms to 0.375 ms (debug, 48 tools) — inside noise,
because for every platform-registered tool `json_schema()` is already a clone of
a stored `Value`, so the cache swapped one clone for a lookup plus a clone. It
was reverted rather than kept: the issue asks for no infrastructure that the
measurement does not justify, and the cache keeps its single job (argument
validation), where it removes a real generation per call.

**F4 (documented, no change).** The turn digest covers the catalogue rather than
the advertised array; see §2, "Finding F4", for why that stays as it is.

**F5 (no aging, no bounded cache).** Memory retained by the schema lifecycle is
one `Value` per registration (28 KB for the 48 tools above), held for as long as
the registry owns the tool. Derived arrays are per-turn values and drop with the
request. There is no unbounded derived cache to bound or age, so no LRU/SLRU,
no eviction policy and no aging counters were added. The cache's scope is
pinned by `a_clone_starts_with_an_empty_schema_cache` and its invalidation by
`removing_async_tool_clears_schema_and_mcp_metadata` (removal drops the entry
with the tool), so the bound is the registration count itself. Memory
pressure, if a catalogue ever causes it, comes from the catalogue itself and
belongs to registration policy, not to a cache behind it.

**F6 (documented, no change).** `caps.rs` serializes the admitted array and the
full catalogue once per build to publish `schema_chars` / `withheld_chars`.
Those numbers reach `tools_schema_chars` and the `INSTRUCTION_BUILD` event, so
they are host-visible telemetry, not a log line that could be skipped on a log
level. They are the largest single item on the build path and are kept as they
are; the cost is per build, not per provider step.

**F7 (fixed).** A name carried by both the build registry and the live overlay
resolved to two different tools. Every surface that publishes a definition —
`all_tools`, `model_tools`, `find_tool`, `capability_tool_names` — answered with
the build registry's entry, but the engine build registered the overlay's entry
after it, and the engine resolves a name to its **last** registration. So the
model was shown one schema and description and a package's same-named tool ran
under them (issue #465: request and execution disagreeing about what one name
means). Both overlay passes in `react_engine`
(`crates/agent/src/agent/agentic/engine.rs`, sync and async) now skip a name the
build registry owns, so the tie falls in the same direction on every surface
rather than following the order two registries happen to be walked. Nothing
else changes: an overlay tool with a name of its own still registers, still
executes, and still appears once in the array (the pre-existing dedup already
advertised a duplicated name once). Regression test:
`a_live_tool_does_not_take_over_a_built_in_name` runs both overlay kinds against
a registered tool of the same name and records which one executed; on the old
build both recorded the overlay's tool.

**F8 (fixed).** A definition the conversation had stopped using still rode every
request. The array is rebuilt per turn from the registry, so nothing remembered
that the model had not touched `git_*` or a package's tool for twenty turns: a
long conversation paid every definition on every step, including the ones it had
left behind, and the history it happened to sit next to was the only thing the
mid-turn check ever looked at. `Agent::scope_candidates` now withholds the names
`react::tool::admission::aged_by_idleness` reports, with
`WithheldReason::Aged`, **only when the request is already over
`react::engine::mid_turn_ceiling(context_budget)`** — the same ceiling the
mid-turn compaction uses, so a definition leaves the array for the same reason
and at the same moment a history gets condensed. Four rules keep it safe: only a
name a `find_tool` result handed over can age, and only once the conversation has
called it (a tool it never asked for — `read_file`, `bash`, the host's core
surface — never ages, and neither does one it never used);
`react::tool::admission::discovered_tool_names` reads the eligible set out of the
search results in the history, so a core definition is not merely unlikely to age
but structurally unable to; idleness is counted in **user turns** rather than
messages (a tool loop's burst inside one turn never ages anything); and a name in
`required_tools` is never aged. The withheld definition stays registered, stays
callable by name, is priced into `Admission::withheld`, and `find_tool` joins the
array in its place — and a call of it resets the clock, which restores it.
Pinned by `an_idle_definition_leaves_a_pressed_request`,
`a_core_definition_is_never_aged`, `a_request_that_fits_keeps_every_definition`,
`a_required_definition_is_never_aged` and the `aged_by_idleness` cases in
`crates/react/src/tool/admission.rs` (`only_the_idle_discovery_ages`,
`a_core_definition_never_ages`,
`a_search_that_named_another_tool_does_not_make_a_name_eligible`,
`a_definition_never_called_never_ages`,
`a_burst_inside_one_turn_does_not_age`, `the_newest_call_resets_the_clock`).

**F9 (fixed).** A repeated tool result was re-sent verbatim on every later step.
Reading the same file twice, re-running a command, listing a directory again: the
newest copy says everything the older ones did, and the older bodies stayed in
the request for the rest of the conversation. `ReactSession::age_context` runs
`crate::llm::fold_duplicate_results` **first** and on EVERY step of every turn
(the policy it is given folds from the first byte: `MIN_FOLD_BYTES == 0`); it
keeps the newest copy of a byte-identical result body verbatim and replaces each
older body with a one-line stub
naming the tool and the turn that holds it. Only a body is replaced, never a
message: every `tool_call_id` stays paired and in order, so provider validation
sees the shape it saw before, and a body whose stub would cost about what it
saves is untouched (the stub must be shorter by `MIN_FOLD_SAVING`). The pass is
deterministic and idempotent (no model call, no clock), so a second run changes
nothing and it never grows a request — that is what lets it run unconditionally
whether or not the request is long. Mechanical
compaction runs only if the request is still over the ceiling afterwards. Pinned
by the `crate::llm::ageing` cases (`an_older_duplicate_is_folded_and_the_newest_is_kept`,
`folding_keeps_every_message_and_its_pairing`,
`unique_and_short_results_are_left_alone`, `three_copies_fold_to_the_newest_one`,
`a_second_pass_changes_nothing`).

**F10 (already correct, now pinned).** An activated Skill's instructions are
turn-scoped state, not history, so a long conversation does not accumulate
Skill bodies in its request the way it accumulated tool results (F9). The
`load_skill` result is rewritten to an acknowledgement and the composed block
goes to the instruction section
(`crates/agent/src/agent/context.rs:3354`, `set_skill_instructions`); the
finished turn releases it in `on_final_answer` (`context.rs:3445`) and the next
turn releases it again in `Agent::reset_skill_runtime`
(`crates/agent/src/agent/agentic/engine.rs:875`), which clears the cached
context too — the case an aborted or cancelled turn leaves behind. Nothing was
changed here: the audit found the lifetime already correct, and the new test
`a_previous_turns_skill_block_never_reaches_the_next_request` pins it, including
a turn that dies before its final answer, and pins that the Skill body never
enters the transcript.

**F11 (fixed).** A definition discovery the model asked for and then never called
could never age, because the turn-based rule of F8 counts idle **user turns from
a call** and a discovery has no call to count from. `find_tool` reveals
`mildly_used_tool`, the model goes elsewhere, and that schema rode every step of
the turn and every later turn of the conversation. Discovery has its own record,
though — the reveal — so it now has its own clock:
`SchemaBudget::expire_aged` (`crates/react/src/engine/schema_budget.rs:268`)
keeps the reveal time and whether the model called the name, and
`aged_uncalled_discoveries` (`crates/react/src/tool/admission.rs:297`) reports a
revealed, uncalled name once it has sat for `AGED_DISCOVERY_IDLE` (300 s).
`age_discovered_tools` (`crates/react/src/engine/mod.rs:390`) runs before each
step of both the sync and the streaming loop, takes those names out of the live
context (`ReactContext::remove_tool`, a no-op default so a context that cannot
shrink keeps its array) and returns their bytes to the turn's budget.

Three rules keep it safe. Only a definition discovery **added** is eligible: the
array the host admitted is not recorded in the budget at all
(`account_initial`), so `read_file` or `bash` can never age out no matter how
long the conversation ignores it. A definition the model **called** is settled
for the rest of the turn (`mark_called`), because that is the work in progress.
And nothing is lost by dropping it: the tool stays registered and callable by
name, the search still reports it, and a later `find_tool` reveals it again —
priced again, which is the point, since the bytes came back when it left.
Pinned by the `engine::ageing_tests` cases
(`an_uncalled_discovery_ages_out_of_the_request`, `a_called_discovery_stays`,
`a_fresh_discovery_stays`,
`a_context_that_cannot_remove_a_tool_keeps_it`) and the `SchemaBudget` cases
`an_uncalled_discovery_expires_and_refunds_its_bytes` /
`a_called_or_fresh_discovery_is_kept`.

**F12 (fixed).** A skill body the conversation stopped using rode every later
request. A reader's `/name` gesture (and a model's `load_skill`) attaches the
skill's whole instructions to a message, and that message stays in the history
for the rest of the conversation — usually the largest single block it carries. A
skill invoked once in turn 3 and never used again was still paid for in turn 30.
`Session::age_context` now runs `react::llm::age_idle_skill_bodies`
(`crates/react/src/llm/ageing.rs`) after the two fold passes: a
`<skill_content name="…">` block whose skill has not been used for
`AGED_SKILL_IDLE_TURNS` (8) user turns keeps its framing and its place, and its
interior becomes one line naming the skill and the call (`load_skill`) that
restores it.

Three rules keep it safe, and they are stricter than F9's because this pass DOES
lose information the request alone cannot recover. It is **off by default**
(`AgeingPolicy::idle_skill_turns == 0`) and the engine
(`ReActEngine::fold_duplicate_bodies`, `crates/react/src/engine/mod.rs:2138`)
arms it only when the request is over the same `mid_turn_ceiling` the tool array
and the mid-turn compaction use — there the choice is between a one-line
reference that `load_skill` undoes and a compaction that drops whole turns.
Idleness is measured from the last **use** — a later block of the same skill or a
`load_skill` naming it — in user turns, so a turn that spends forty steps inside
a skill keeps it. And the stub names its own way back, so the model can restore
the instructions in one call instead of guessing. Pinned by the
`llm::ageing::tests` cases `an_idle_skill_body_is_aged_out`,
`a_skill_loaded_inside_the_horizon_stays`,
`a_turn_of_work_inside_the_skill_keeps_it`, `skill_ageing_is_off_by_default`, and
end to end by the agent case `an_idle_skill_body_leaves_a_pressed_request`, which
runs one real turn over a recorded prompt: over the ceiling the body is gone and
`load_skill` named, with no ceiling the body is untouched.

**F13 (checked; one gap fixed).** The host's per-turn context — the runtime
snapshot, the time-context, the framed `AGENTS.md` render, recalled memory, the
plan and extension instructions — rides the request as leading `Developer` rows,
so the question is whether F9's dedup reaches them. Measured, it does not:
`fold_duplicate_results` rewrites only `LlmMessage::ToolResult` bodies, and the
skill passes read `Developer` text only for a `<skill_content>` block (two
byte-identical context rows fold to nothing — `folded == 0`, pinned by
`one_turn_never_injects_the_same_block_twice` — while two identical
`<skill_content>` rows in `Developer` rows fold to one).
Context rows are deduped one layer EARLIER instead, and by a stricter rule than
exact text, because these blocks move on their own: `ContextAssembly::inject`
(`crates/bsh/src/context.rs:261`) and `inject_snapshot` (`:325`) drop a block
whose exact text already sits in the session log, and the per-turn SLOTS
(`ContextSlot::{Runtime, Time, Instructions}`, `keep_current`) make the current
turn's copy REPLACE an earlier one, so a long live session carries one snapshot,
one time-context and one instructions row instead of one per turn; extension and
plan rows are turn-scoped projections with the same replace-not-stack rule
(issues #436, and `a_long_live_session_keeps_one_row_per_slot`,
`a_changed_snapshot_replaces_the_expired_one`,
`changed_instructions_replace_the_expired_block`,
`the_typed_path_keeps_one_instructions_block_across_turns`). The engine's own
transient notes (`HostGuidance`) are cleared every request, so they cannot
accumulate either.

One gap did exist: both inject paths compared a candidate block only against
rows already in the session, never against the block they had just pushed, so a
batch carrying two byte-identical blocks (two contributions rendering the same
body) placed both — and the fold pass could not merge them afterwards, because
a context row is neither a tool result nor a skill block. `already_injected`
(`crates/bsh/src/context.rs`, used by both paths) closes it: provenance is not
lost, because the transcript's injection records are built from the selected
blocks, not from the rows that landed. Pinned by
`one_turn_never_injects_the_same_block_twice`.

The manifest footer bounds how much of that case is reachable: the request
manifest rides the first block, so two identical bodies differ by that footer
unless a host-runtime block carries the manifest and leaves both copies plain.
The test builds the shape where they ARE byte-identical — a host-runtime block
plus two contributions — because that is the only shape the check can and should
fire on; a batch whose copies differ by the manifest is not one block carried
twice but two texts, and neither inject nor the fold pass guesses.

**F14 (fixed).** The array was deduplicated by name in `admit`
(`candidates.sort_by` + `dedup_by`), and then `Agent::fill_model_tools` appended
the hosted `web_search` and the skill search AFTER that point. A registry tool
that owned one of those names therefore produced TWO entries of one name in one
request: two definitions of a tool, which is the duplicate the request must not
carry. `fill_model_tools` now deduplicates by name after its sort, which is
stable and keeps the array's own definition (the one the model was admitted and
the one a call resolves to), so the hosted entry only joins a name nobody holds.
BSH itself never hit it — `caps.rs` forces `config.web_search = false` with a
comment saying exactly this, because its search is a local tool — but the
framework could, and no test pinned it. Pinned by
`a_hosted_tool_never_doubles_a_registered_name`, which registers a tool named
`web_search` and asserts the array holds it once, with the registry's
description; on the old build it held two.

## 5. Acceptance criteria → where the evidence is

One row per criterion in issue #465, so a reviewer can check the claim instead of
trusting the prose. "Test" means a test name in the tree; "§" means a section of
this document.

### Audit and architecture

| Criterion | Evidence |
|---|---|
| Lifecycle map with owners, call sites and representations | §1 — registration → derivation → admission → snapshot → wire, each step with its owner (`registry.rs`, `agentic/mod.rs`, `react/src/tool/admission.rs`, `context_assembly.rs`, adapter) |
| History vs provider definitions vs internal cache, kept distinct | §1: the transcript is `AgentSession`'s messages (only F9's duplicate **body** is ever replaced), the per-request definitions are `ProviderRequest::tools` rebuilt per turn, and the internal cache is `ToolRegistry::schema_cache`, read by validation only |
| Admission, discovery, required-tool protection, deterministic order, digest documented and reused | §1 rows Scope, Admit, Discover and the generated-once table, §2 F4; order pinned by `capability_tool_names_lists_exactly_what_the_array_carries`, protection by `a_required_definition_is_never_aged` and `a_request_that_fits_keeps_every_definition` |
| Whether durable historical request snapshots exist | §2 "Historical request snapshots are not durable" — `Session` + `ToolEvent` (name and output) are persisted, `ProviderRequest` is per-turn and held only by test seams |

### Correctness

| Criterion | Evidence |
|---|---|
| Invocation/result history and replay relationships intact | F9 replaces a duplicate **body** only; `folding_keeps_every_message_and_its_pairing` |
| Same-name duplicates and built-in/live precedence deterministic and tested | F7; `a_live_tool_does_not_take_over_a_built_in_name`, `a_name_is_unique_across_both_registries` |
| Replacement/removal cannot leave stale validation or provider definitions | `removing_async_tool_clears_schema_and_mcp_metadata`, `a_live_tool_removal_and_replacement_reach_the_catalogue`, `a_clone_starts_with_an_empty_schema_cache` |
| In-flight snapshot immutable under a live registry change | `a_request_snapshot_keeps_its_definitions_across_a_live_mutation` — the array held before a removal keeps its bytes |
| Digest identifies the exact advertised definitions | **Deviation, documented**: F4 — the digest covers the catalogue and is computed once per turn. Keying it on the array would make identity track intent classification. Follow-up §7.2 |
| Admission/authorization authoritative and cache-independent | §2 last bullet; `execute` resolves the live registration, the cache is read only for validation |
| Withheld tools stay discoverable in the shared budget | F8/F11 rules; `an_idle_definition_leaves_a_pressed_request`, `a_core_definition_is_never_aged`, the `engine::ageing_tests` cases |
| Adapters get complete definitions in deterministic order | the array is unchanged by this work; §3.2 item 4, `capability_tool_names_lists_exactly_what_the_array_carries` |

### Performance

| Criterion | Evidence |
|---|---|
| A bottleneck measured before any new cache/aging policy | §3.1/§3.2 (baseline and per-item costs); the schema-cache candidate was measured and reverted (F2) |
| An added cache demonstrably helps | nothing was kept as a cache: the retained optimization is the names path, 0.366 → 0.017 ms debug (21×) and 0.036 → 0.002 ms release (18×), §3.1 rows 2–3 |
| Cache scope, invalidation, clone behavior, bounded memory have tests | `a_clone_starts_with_an_empty_schema_cache` (scope + clone), `removing_async_tool_clears_schema_and_mcp_metadata` (invalidation); the bound is the registration count (F5) |
| Request bytes reported separately from internal CPU/allocation | §3.1/§3.2 are internal; §3.3 is request bytes (F8 18.2% of the array, F9 86.9% of the history) |
| No speculative infrastructure where no bottleneck was demonstrated | F2 (shared schema reverted), F5 (no LRU/aging), F4 (digest left alone) |

### Regression

| Criterion | Evidence |
|---|---|
| Existing admission, discovery, budget, validation, extension, multi-agent and adapter tests pass | `cargo test -p agent`: lib 656 passed / 3 ignored, integration targets 32 passed; `cargo test -p react --lib`: 246 passed; `cargo test -p bsh --lib`: 2925 passed / 12 ignored; `cargo check --workspace --tests` clean. Two environment notes from running this: the bsh suite opens more files than the 256 soft `ulimit -n` macOS defaults to (without raising it, unrelated `caps::` tests fail with `TooManyOpenFiles`), and one run saw the pre-existing gpui scheduler flake `every_listed_command_runs_a_real_handler` (in the 4.1.35 baseline, passes in isolation and on the next full run) |
| Live add/remove/replacement, clone isolation, snapshot vs mutation, failure paths | tests named in the two sections above, plus `a_live_tool_removal_and_replacement_reach_the_catalogue` and `a_clone_starts_with_an_empty_schema_cache` |
| Cross-platform tests pass for the touched code | **Not verified here** — this audit ran on macOS only. The touched code is platform-neutral (`BTreeMap`/`Value`/`Arc`); the Windows/Linux check is CI's |

Two rows are honest deviations rather than passes: the digest (§7.2) and the
cross-platform run. Both are stated with their reasons instead of being claimed.

## 6. What a reviewer should re-check

- The names path lists the same set, in the same order, with the same
  duplicate-name precedence as the array (pinned by tests).
- A duplicated name executes the definition the request carried: the overlay
  contributes only names the build registry does not own (F7, pinned by
  `a_live_tool_does_not_take_over_a_built_in_name`).
- A withheld tool is still reachable: admission, `schema_withheld` and
  `find_tool` were not touched by this work.
- Nothing ages while the request fits: `aged_tool_names` returns nothing without
  a `mid_turn_ceiling`, so a healthy conversation's array is the one it always
  carried (F8). The duplicate folds (F9) are the exception by design: they run on
  every step, because a second copy of a body is bytes whether or not the request
  is long, and a fold never grows a request.
- Nothing is withheld that the model cannot get back: an aged definition is
  reported with `WithheldReason::Aged`, priced in `Admission::withheld`,
  advertised to `find_tool`, and restored by calling it again or by the request
  coming back under the ceiling. The same holds for F11's time-based case: an
  aged discovery left the request, not the registry.
- A definition the turn was **given** can never age out: the eligible set is read
  from the `find_tool` results in the history
  (`react::tool::admission::discovered_tool_names`), so the admitted array
  (`read_file`, `bash`, the host's core tools) is untouched however long it sits
  unused (F8, F11). The agent-level case is
  `a_core_definition_is_never_aged`.
- A skill body leaves only under pressure, only after `AGED_SKILL_IDLE_TURNS` of
  no use, and always with `load_skill` named in the stub that replaces it (F12,
  `skill_ageing_is_off_by_default`, `an_idle_skill_body_is_aged_out`).
- Host context rows are deduped where they are PLACED, not where the request is
  folded: one row per per-turn slot, extension and plan rows turn-scoped, and no
  block placed twice in one turn (F13). If you change an inject path, the tests
  to keep green are `a_long_live_session_keeps_one_row_per_slot`,
  `changed_instructions_replace_the_expired_block` and
  `one_turn_never_injects_the_same_block_twice`.
- One name rides the request once, including after the hosted entries are
  appended (F14, `a_hosted_tool_never_doubles_a_registered_name`).
- Nothing in the change reads or writes a cache on an authorization or
  admission decision.
- A definition the request still needs is never dropped: nothing ages while the
  request fits, an aged name stays callable and discoverable, and the surviving
  definitions keep their content and their deterministic order. Request bytes
  change only through F8 (definitions the conversation stopped using) and F9
  (older byte-identical copies of a result); F8 is a no-op while the request
  fits, which `a_request_that_fits_keeps_every_definition` pins, and F9 only ever
  replaces a duplicate with something strictly shorter, which
  `unique_and_short_results_are_left_alone` pins.

## 7. Open follow-ups (not done here)

1. `Arc<Value>` for `LlmTool::parameters` (F2), if a profile of the release
   build shows the per-derivation clone mattering next to provider latency.
2. A per-request array identity in `fill_model_tools` (F4), if a consumer needs
   one; additive field only.
3. The metadata projections in the JS and Python bindings
   (`crates/jsbos/src/agent.rs:107`, `crates/nbos/src/agent.rs:154`) build a
   name→metadata map by inserting the live overlay last, so a duplicated name
   reports the overlay's category and tags while the built-in's schema,
   description and execution are what a call uses. Metadata only — no
   definition or routing depends on it — so it was left alone here; align it
   with F7 if a host ever reads it to explain a tool.
4. A package whose tool name a built-in already owns is now skipped silently by
   the engine (the registration itself still succeeds). A one-line warning in
   the extension host's install path would name the shadowed tool, which is a
   diagnosability improvement, not a correctness one.
5. A `find_tool` result body carries the discovered definition's description and
   full `parameters`, and that body stays in the history for the rest of the
   conversation while the array pass (F8/F11) only takes the definition out of
   the array. The bytes are bounded per discovery by the per-tool schema limit
   (`DEFAULT_PER_TOOL_BUDGET`, 16 KiB) and by how many exact-name lookups the
   conversation makes, and they are not the duplicate F9 folds (the body is not
   byte-identical to the array entry, and a second identical lookup IS folded).
   Aging the body is a real option, but it must not be done by blanking it:
   `discovered_tool_names` reads the ageing rule's own eligible set out of those
   bodies, so a stubbed body would make the aged name ineligible and its
   definition would return to the array on the next turn — an oscillation. It
   needs the eligibility record moved off the body first, which is its own
   change.
6. Two definitions that share a schema under DIFFERENT names are not
   deduplicated, and should not be: the name is the provider-facing identity and
   what a call resolves to, so a request must carry a definition for each name it
   offers. Deduplication in this codebase is by name (`all_tools`, `admit`,
   `fill_model_tools` after F14), which is the only dedup that can remove bytes
   without removing a capability.
