## Summary

Perform an evidence-driven audit and focused optimization of BSH's existing Tool Schema lifecycle and per-request tool-definition assembly.

**This issue is a gap-closing optimization, not a proposal to build a second Tool Registry, a new Context Selector, or a durable schema cache by default.** The current code already implements deterministic tool-name deduplication, intent-based admission, schema byte budgets, deferred discovery through `find_tool`, required-tool protection, a per-registry schema cache, and tool-schema revision/digest reporting. The first task is to preserve and build on those mechanisms.

The motivating concern is repeated Tool Schema work across turns: schema generation/materialization, cloning, serialization, admission, digest calculation, and provider request construction. The work must determine which of these costs are real and optimize only the measured bottlenecks.

## Repository baseline (verified on the default branch during issue refinement)

Relevant existing implementation:

| Concern | Existing implementation | Consequence for this issue |
|---|---|---|
| Tool definitions | `LlmTool` in `crates/react/src/llm/types.rs`; provider-facing request carries a separate tool-definition array | Tool schemas are not ordinary `LlmMessage` history entries. Do not design this as deleting or compacting schemas from transcript messages. |
| Tool-name deduplication and stable order | `Agent::all_tools()` in `crates/agent/src/agent/agentic/mod.rs` sorts by name and deduplicates duplicate names; `admit()` does the same for candidate definitions | Do not add another name-based deduplication pass. Inspect duplicate-name precedence and whether schema equivalence across distinct names is meaningful before proposing content deduplication. |
| Intent and scope selection | `split_for_intent()`, `InitialToolScope`, `Agent::scope_candidates()` | Existing request-time selection already excludes irrelevant initial tools while retaining discovery. |
| Byte budget and required tools | `AdmissionPolicy`, `admit()`, `Agent::admit_model_tools()` | Existing byte ceilings, required-tool protection, reserve, and omission reasons must remain authoritative. This is a byte budget, not a precise tokenizer-based token budget. |
| Deferred schema discovery | `find_tool`, `SchemaBudget`, `react/src/engine/schema_budget.rs` | Withheld tools remain discoverable; initial definitions and later reveals share a per-turn budget. Do not build a parallel discovery or budget mechanism. |
| Schema cache | `ToolRegistry::schema_cache` in `crates/agent/src/tools/registry.rs`, keyed by tool name and populated at registration / cache miss | A cache exists, but its lifecycle, clone behavior, invalidation, and whether request assembly benefits from it require measurement. `Agent::all_tools()` currently obtains schemas through tool definitions and must be profiled separately from argument-validation cache use. |
| Context identity | `crates/bsh/src/runtime/context_prepare.rs` computes a digest from the actual advertised tools; `context_assembly.rs` records tool-schema revision in request versions | Extend or correct existing revision/digest semantics only if a concrete invalidation or identity gap is demonstrated. |
| Provider request | `ProviderRequest` carries the exact messages and tool definitions for an individual provider call | Preserve the typed request snapshot and adapter contract. Provider APIs generally require the tool definitions in each request; an internal registry reference cannot replace the provider-facing definitions. |

Relevant documentation:
- `docs/bsh-prompts.md`: stable, name-sorted provider prefix; intent-scoped tools; 64 KiB per-turn schema budget and discovery reserve.
- `docs/rust-user-guide.md`: `find_tool` and tool admission behavior.
- `docs/context-assembly-engine.md`: immutable per-request ProviderRequest and schema/revision identity.
- `docs/rfc/tools-2.0.md`: existing tool lifecycle and capability boundaries.

The code and tests on the implementation branch remain the source of truth; re-check these paths before changing them.

## Correct problem statement

There are three distinct things that must not be conflated:

1. **Historical conversation messages**: user/assistant/reasoning/tool-call/tool-result events. Tool invocations and results are history; their identities, ordering, and relationships must not be deduplicated or removed.
2. **Per-request provider tool definitions**: the current tool array sent alongside messages. It is rebuilt/selected for provider requests and is not simply a repeated schema message in transcript history.
3. **Internal schema materialization/cache**: typed definitions and JSON Schema values used by registration, validation, admission, digesting and provider serialization.

Standard provider request formats do not generally accept a content-addressed schema reference in place of a tool definition. Therefore, internal deduplication can reduce allocations, repeated schema generation or storage, but it cannot be assumed to reduce the bytes/tokens sent on every provider call. Likewise, aging a schema out of an internal cache does not remove it from the provider request unless the existing admission/discovery policy independently excludes it.

The implementation must establish which cost is dominant before choosing an algorithm.

## Goals

1. Map the real schema lifecycle from tool registration through `all_tools`, admission/discovery, ProviderRequest construction, provider serialization, validation and telemetry.
2. Measure repeated schema generation, cloning, canonicalization/serialization, hashing, allocation and request assembly costs.
3. Reuse the existing registry, admission, discovery, context identity and ProviderRequest mechanisms.
4. Fix any demonstrated stale-cache or invalidation issue, especially around live tool registration/removal, registry cloning and schema changes.
5. If repeated internal schema materialization is material, introduce the smallest suitable immutable/shared representation or cache with explicit invalidation and bounded lifetime.
6. Preserve deterministic provider tool ordering and stable prompt prefixes.
7. Preserve exact tool-call history, current admission policy, discovery reachability and authorization boundaries.
8. Add measurements and regression tests proving the optimization is beneficial.

## Non-goals

- No new durable content-addressable Schema Registry unless the audit proves existing storage cannot meet a concrete requirement.
- No new history-level schema references or schema garbage collection by default. Tool schemas are not ordinary transcript messages.
- No generic TSLM subsystem or new crate unless the existing abstractions demonstrably cannot host the needed behavior.
- No second LRU/SLRU policy layered over existing admission and discovery.
- No second Context Schema Selector or independent token budget.
- No destructive transcript compaction, Tool Call/Tool Result deduplication, or changes to event ordering.
- No attempt to omit provider-required tool definitions by sending only fingerprints/references.
- No assumption that internal schema deduplication reduces provider input tokens or billing.
- No authorization, availability, or Tool Admission decisions based on cache presence.
- No broad rewrite of ToolRegistry, Agent, ProviderRequest, or provider adapters.

## Required investigation

### 1. End-to-end lifecycle and data ownership

Trace and document actual call paths and ownership for:
- Tool registration and schema creation.
- `ToolRegistry::schema_cache` insertion, lookup, clone and invalidation.
- `Agent::all_tools()`, `scope_candidates()`, `admit_model_tools()`, `model_tools()`.
- `find_tool` catalogue and reveal path.
- `SchemaBudget` accounting across initial advertisement and reveals.
- ProviderRequest construction and provider adapter serialization.
- `tool_schema_digest` and context/version fingerprint generation.
- Tool argument validation and use of cached schema values.
- Conversation transcript persistence and any historical request/audit snapshot persistence.

Explicitly identify whether a schema is generated once or repeatedly at each boundary. Do not infer persistence of ProviderRequest snapshots from in-memory types alone.

### 2. Correctness and invalidation audit

Verify:
- Whether a registered tool's schema is immutable for the lifetime of that registration.
- What happens when an extension tool is added, replaced or removed.
- Whether registry clones intentionally rebuild their schema cache and what the cost is.
- Whether same-name duplicate resolution is deterministic and consistent with invocation routing.
- Whether the digest covers every behaviorally significant provider-facing schema field and the actual admitted/revealed set.
- Whether provider/model/API dialect changes invalidate the appropriate derived representation.
- Whether schema generation can fail and whether errors are currently hidden by fallback/default behavior.
- Whether any mutable tool can change its schema after registration without invalidating cached validation data.

Fix only demonstrated correctness gaps; do not introduce schema versioning solely as a speculative future-proofing layer.

## Candidate optimization options (choose only after measurement)

### A. Shared immutable schema representation

If repeated `json_schema()` calls or clones dominate:
- Materialize the schema once at registration or live-tool insertion.
- Share immutable data using the repository's established ownership pattern (e.g. `Arc`) where it avoids meaningful cloning.
- Reuse that same typed schema for request projection, validation and digest input where contracts allow.
- Avoid retaining multiple independently serialized copies of the same schema.
- Keep provider-specific conversion at the adapter boundary.

Do not make the cache globally shared if registry/Agent scope isolation would be weakened.

### B. Cache key and invalidation

If cache correctness or repeated conversion is a demonstrated issue:
- Key by stable registration identity plus a schema revision/fingerprint, not tool name alone when a name can be rebound to a different definition.
- Include provider dialect only for cached provider-specific projections; a provider-neutral internal schema should not be fragmented by endpoint.
- Invalidate on tool replacement/removal, live extension lifecycle changes, or any supported schema mutation.
- Define clone semantics explicitly: shared immutable entries may be shared; mutable admission/withheld state must remain per Agent/request.
- Bound cache lifetime to the owning registry/runtime unless measurements justify another scope.

Do not persist LRU timestamps or counters unless there is a demonstrated cross-process requirement.

### C. Optional bounded hot cache / aging

Only add aging if profiling shows a meaningful memory-retention problem after the existing registry lifecycle is accounted for.

If justified:
- Prefer a simple bounded cache scoped to the owning registry.
- Pin schemas required by an in-flight request or invocation.
- Evict only derived in-memory representations; never remove tool registrations, durable invocation facts, or data needed for replay.
- A cache miss regenerates/reloads the same current schema through the authoritative registry.
- Use a simple LRU first. Adopt SLRU/2Q only if workload benchmarks show scan pollution or one-off tools evicting a frequently reused working set.
- If all entries are in use, do not invalidate live references; defer eviction or report bounded pressure.
- Do not conflate cache eviction with request-time admission. The existing admission policy decides which definitions are sent.

### D. Request assembly and provider prefix

- Reuse the existing admission decision instead of recalculating it independently for telemetry, capability views and provider serialization.
- Avoid repeated schema JSON serialization where the provider adapter can consume the same immutable typed definition.
- Preserve the current deterministic name ordering unless a provider contract requires another stable order.
- Keep the request's schema digest/revision consistent with the exact tool set serialized.
- Measure provider request bytes and cache behavior separately from internal CPU/allocation savings.

## Algorithm and lifecycle contract

The default implementation should remain simpler than the original proposed TSLM:

1. **Register**: create/validate the tool's schema and associate it with the registration identity.
2. **Materialize**: build or retrieve the immutable schema representation; count cache hit/miss and generation cost.
3. **Assemble candidates**: use the existing Agent tool catalogue and current live registrations.
4. **Admit**: call the existing intent/scope and `AdmissionPolicy` logic once; required tools remain protected and withheld tools remain discoverable.
5. **Snapshot**: capture the exact admitted tool definitions and matching schema revision/digest in the existing ProviderRequest.
6. **Serialize**: provider adapter emits the required full definitions in deterministic order.
7. **Execute**: validate and execute against the authoritative current registration; cache state never authorizes execution.
8. **Invalidate**: registration replacement/removal invalidates only derived entries for that registration; in-flight requests retain their immutable snapshot until completion.
9. **Evict (only if justified)**: remove an unreferenced derived cache entry under a bounded memory policy; a later request rematerializes it from the authoritative registration.

A durable historical schema snapshot is a separate requirement and may be proposed only if audit/replay currently lacks the exact historical provider request data. If required, specify retention, compatibility and persistence ownership in a separate design change rather than silently adding it to this performance issue.

## Benchmark and telemetry plan

Establish baseline and compare before/after using:
- Small built-in tool set.
- Large extension/MCP tool catalogue.
- Repeated multi-step Agent turns with unchanged registrations.
- Live tool add/remove/replacement during a conversation.
- Many Agent clones created per turn.
- Discovery-heavy turns with multiple `find_tool` reveals.
- Cold and warm registry/cache cases.

Measure separately:
- Calls and time spent in `json_schema()`.
- Schema clone count and bytes allocated.
- Admission/scope computation time.
- Schema bytes accounted by existing admission.
- Serialization time and provider request bytes.
- Digest/fingerprint computation time.
- Validation cache hit/miss.
- Cache memory footprint and eviction/rehydration if an aging cache is justified.
- Context assembly and end-to-end request preparation P50/P95.
- Provider prompt-cache metrics only where the provider reports them.

Reuse existing telemetry, including request composition and schema-budget accounting. Do not log schema contents, tool arguments, credentials or sensitive data.

## Acceptance criteria

### Audit and architecture
- [ ] A checked-in lifecycle map identifies the actual owners, call sites and data representations from registration to provider wire serialization.
- [ ] The design explicitly distinguishes transcript history, provider request tool definitions, and internal schema caches.
- [ ] Existing admission, discovery, required-tool protection, deterministic ordering and context digest behavior are documented and reused.
- [ ] The audit determines whether historical provider request snapshots are durably available; no assumption is made from in-memory structs.

### Correctness
- [ ] Tool invocation/result history remains unchanged and replay relationships remain intact.
- [ ] Same-name duplicate handling and built-in/live overlay precedence are deterministic and tested.
- [ ] Schema changes/replacement/removal cannot leave stale validation or provider definitions.
- [ ] In-flight ProviderRequest snapshots remain immutable if the live registry changes.
- [ ] Schema digest/revision identifies the exact advertised tool definitions for the request.
- [ ] Tool Admission and authorization remain authoritative and independent of cache state.
- [ ] Withheld tools remain discoverable within the existing shared schema budget.
- [ ] Provider adapters continue receiving complete valid definitions in deterministic order.

### Performance
- [ ] Benchmarks identify a measurable bottleneck before adding a new cache/aging policy.
- [ ] Any added cache demonstrably reduces schema generation, serialization, allocations or memory without material regression elsewhere.
- [ ] Cache scope, invalidation, clone behavior and bounded memory behavior have tests.
- [ ] Request-byte/token changes are reported separately from internal CPU/allocation savings.
- [ ] If no meaningful bottleneck or safe optimization is found, document the evidence and close the implementation portion without adding speculative infrastructure.

### Regression
- [ ] Existing tool admission, deferred discovery, schema budget, tool validation, extension lifecycle, multi-Agent and provider adapter tests pass.
- [ ] Tests cover live add/remove/replacement, clone isolation, concurrent request snapshot vs registry mutation, and failure paths relevant to the chosen optimization.
- [ ] Cross-platform tests pass for the touched code.

## Suggested implementation breakdown (each story <= 3 working days)

| Story | Scope | Estimate |
|---|---|---:|
| TSLM-01 | Trace current schema lifecycle and establish allocation/latency baseline | 2 days |
| TSLM-02 | Audit cache correctness, invalidation, clone semantics and request snapshot consistency | 2 days |
| TSLM-03 | Implement the smallest measured optimization (shared immutable schema/materialization reuse) | 3 days |
| TSLM-04 | Add bounded cache aging only if memory profiling justifies it; otherwise record no-op decision | 2 days |
| TSLM-05 | Add metrics, benchmarks and regression tests for lifecycle and provider request assembly | 3 days |

Stories are conditional on findings; do not implement a story whose prerequisite evidence does not justify it. Each remains independently reviewable and no more than three working days.

## Implementation order

1. Audit current default-branch code and existing tests; update this issue's baseline if the implementation has moved.
2. Capture reproducible baseline timings and allocation profiles.
3. Fix demonstrated correctness/invalidation problems first.
4. Reuse immutable schema materialization only where measured to help.
5. Add bounded in-memory aging only if profiling proves it is needed.
6. Verify request identity, provider serialization, discovery, replay and performance.

## Constraints

- Preserve the existing BSH Agent/Runtime/ToolRegistry/Context Assembly architecture.
- Reuse existing tool admission, schema budget, deferred discovery and ProviderRequest.
- Do not introduce a second tool catalog, schema selector, or token budget.
- Do not assume standard provider APIs can consume schema fingerprints/references instead of full tool definitions.
- Do not use JSON canonicalization or hashing as a substitute for understanding provider schema semantics.
- Keep authorization, capability availability and invocation routing separate from cache state.
- No unrelated refactoring or speculative abstraction layers.

